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

use crate::{
    ASSET_PLUGIN_ID, Asset, AssetDependencyEdge, AssetError, AssetEvents, AssetHandleId,
    AssetPathError, AssetProductRef, AssetServer, AssetSlotRevision, AssetStateError, AssetStates,
    Assets, Handle, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
};

mod io_scheduler;
pub(crate) use io_scheduler::IoScheduler;
pub use io_scheduler::{IoLimits, IoPriority, IoSchedulerStats};
mod loader;
mod managed;
mod pending;

/// Poll once per update. These tasks run on the pool and the frame loop drives retries.
#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(crate) fn poll_task<T>(task: &mut nara_app::tasks::Task<T>) -> Option<T> {
    use std::task::{Context, Poll, Waker};
    match std::pin::Pin::new(task).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}
#[cfg(feature = "cooked-portable")]
mod prefetch;
pub use managed::*;
#[cfg(feature = "cooked-portable")]
pub use prefetch::AssetPrefetches;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
mod project_reload;

use loader::{LoadOutcome, RegisteredLoader, TransientLoadError};
pub use loader::{prepare_asset, prepare_asset_product};
use pending::{already_settled, load_sync};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub use project_reload::{
    AssetReloaded, ProjectReloadBatch, ProjectReloadCommit, ProjectReloadConsumer,
    ProjectReloadValidation,
};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use project_reload::{
    PreparedProjectReload, ProjectReload, prune_project_imports, resident_project_import_sources,
};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use project_reload::{ProjectImportObservations, ProjectLoad, record_project_import_observations};

const MAX_DEPENDENCY_DECODE_DEPTH: usize = 64;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AssetLoadError {
    #[error("cannot admit {reference}: estimated {estimated_bytes} bytes with limits {limits:?}")]
    IoAdmission {
        reference: AssetProductRef,
        estimated_bytes: u64,
        limits: IoLimits,
    },
    #[error("I/O capacity is currently occupied for {reference}")]
    IoBusy { reference: AssetProductRef },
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
    #[cfg(feature = "cooked-portable")]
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
    #[error("product {reference} requires a positional streaming source")]
    StreamingRequired { reference: AssetProductRef },
    #[error("the runtime source cannot probe residency of '{reference}'")]
    ResidencyUnknown { reference: AssetProductRef },
    #[error(transparent)]
    ResidencyProbe(Arc<AssetLoadError>),
    #[error("active GPU staging leases leave fewer than {requested} of {limit} bytes available")]
    GpuStagingBusy { requested: usize, limit: usize },
    #[cfg(feature = "cooked-portable")]
    #[error(transparent)]
    Segment(#[from] crate::SegmentError),
    #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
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
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    #[error("project inputs for '{reference}' changed during preparation")]
    ProjectInputsChanged { reference: AssetProductRef },
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    #[error("project reload rejected: {message}")]
    ReloadRejected { message: String },
    #[error(transparent)]
    Publish(#[from] AssetStateError),
}

/// Reads all bytes for one load from the same source and records dependency edges.
pub struct AssetLoadContext<'a> {
    reference: AssetProductRef,
    mode: RuntimeAssetMode,
    source: &'a RuntimeAssetSource,
    permit: Option<&'a mut io_scheduler::Permit>,
    estimated_bytes: u64,
    dependencies: Vec<AssetDependencyEdge>,
    active_decodes: Vec<AssetProductRef>,
    last_transient_error: Option<TransientLoadError>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    staged_imports: Option<&'a mut BTreeMap<AssetId, Arc<ProjectImport>>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_imports: BTreeMap<AssetId, Arc<ProjectImport>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_inputs: ProjectImportObservations,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    catalogue: Option<crate::ProjectAssetDatabase>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    registry: Option<&'a AssetLoaderRegistry>,
}

/// Decodes one type of runtime asset on the asset server's worker or synchronous path.
pub trait AssetLoader: Send + Sync + 'static {
    type Asset: Asset;
    type Error: Error + Send + Sync + 'static;

    fn cooked_kind(&self) -> Option<NpakEntryKind>;
    fn streaming_required(&self) -> bool {
        false
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error>;

    /// Optional streaming load hook invoked BEFORE reading the full product payload.
    ///
    /// Return `Ok(Some(asset))` to satisfy the load directly via positional/sliced reads (e.g.
    /// NIMG v1 tail-first mip streaming). Return `Ok(None)` to fall back to the full-payload
    /// [`Self::load`] path.
    fn try_load_streaming(
        &self,
        _context: &mut AssetLoadContext<'_>,
    ) -> Result<Option<Self::Asset>, AssetLoadError> {
        Ok(None)
    }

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
    estimated_bytes: u64,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project: Option<ProjectLoad>,
}

impl<T: Asset> PreparedAsset<T> {
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn map<U>(self, map: impl FnOnce(T) -> U) -> PreparedAsset<U> {
        PreparedAsset {
            value: map(self.value),
            dependencies: self.dependencies,
            dependency_edges: self.dependency_edges,
            estimated_bytes: self.estimated_bytes,
            project: self.project,
        }
    }

    /// Wraps an already prepared value without any external byte dependencies.
    pub fn from_value(value: T) -> Self {
        Self {
            value,
            dependencies: Vec::new(),
            dependency_edges: Vec::new(),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            estimated_bytes: 0,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project: None,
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
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if let Some(project) = &self.project {
            project.check_current()?;
        }
        self.publish_current(world, handle, None)
    }

    fn publish_current(
        self,
        world: &mut World,
        handle: Handle<T>,
        origin: Option<(Request, u64)>,
    ) -> Result<(), AssetLoadError> {
        let ticket = publication_states(world)?.prepare_commit(handle)?;
        world.init_resource::<Assets<T>>();
        // Reinsertion can run a newer publication. Keep this insertion's slot identity.
        world.flush();
        if crate::plugin::superseded(world, &ticket)? {
            return Ok(());
        }
        let version = ticket.version();
        let (previous, slot) =
            world.resource_scope(|world, mut assets: nara_ecs::Mut<Assets<T>>| {
                crate::plugin::with_publication(world, Some(&mut assets), |publication| {
                    publication.replace(
                        ticket,
                        self.value,
                        crate::plugin::Dependencies {
                            products: self.dependencies,
                            edges: self.dependency_edges,
                        },
                    )
                })
                .map(|previous| (previous, assets.slot_revision(handle)))
            })?;
        if !crate::plugin::published_at_least(world, handle, version) {
            return Err(AssetStateError::StaleCommit { id: handle.id() }.into());
        }
        if world.resource::<Assets<T>>().slot_revision(handle) != slot {
            return Ok(());
        }
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if world
            .resource::<AssetStates>()
            .state(handle.id())
            .is_some_and(|state| {
                world.get_resource::<AssetServer>().is_none_or(|server| {
                    server.runtime_source_generation() == state.published_source_generation()
                })
            })
        {
            record_project_import_observations(world, handle.id(), self.project, false);
        }
        if let Some((request, bytes)) = origin
            && !world
                .resource::<AssetServer>()
                .is_typed_residency_externally_governed::<T>()
        {
            crate::residency::record(world, handle.id(), slot, request.source_generation, bytes);
        }
        drop(previous);
        Ok(())
    }

    fn into_publication(self, request: Request, bytes: u64) -> DecodedAsset {
        let id = request.handle;
        Box::new(move |world| {
            let handle = world
                .get_resource::<AssetServer>()
                .and_then(|server| server.get_handle::<T>(id))
                .ok_or(AssetError::UnknownAssetHandleId(id))?;
            self.publish_current(world, handle, Some((request, bytes)))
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

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use crate::source::ProjectImport;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use crate::source::ProjectImportInputs;

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
#[derive(Default, nara_ecs::Resource)]
pub(crate) struct PublishedProjectImports {
    entries: BTreeMap<
        AssetHandleId,
        (
            Option<AssetSlotRevision>,
            Arc<project_reload::WatchedInputs>,
        ),
    >,
    removal_epoch: u64,
    next_prune: Option<std::time::Instant>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AssetLoaderRegistry {
    loaders: Arc<HashMap<TypeId, RegisteredLoader>>,
}

impl AssetLoaderRegistry {
    #[must_use]
    pub fn contains<T: Asset>(&self) -> bool {
        self.loaders.contains_key(&TypeId::of::<T>())
    }

    fn kind_loader(&self, kind: NpakEntryKind) -> Result<RegisteredLoader, AssetError> {
        let mut loaders = self
            .loaders
            .values()
            .filter(|loader| loader.0.cooked_kind() == Some(kind));
        let loader = loaders.next().ok_or(AssetError::MissingKindLoader(kind))?;
        if loaders.next().is_some() {
            return Err(AssetError::AmbiguousKindLoader(kind));
        }
        Ok(loader.clone())
    }
}

type DecodedAsset = Box<dyn FnOnce(&mut World) -> Result<(), AssetLoadError> + Send + Sync>;

// Coalesced requests keep the strongest mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RequestMode {
    Load,
    RetryInitial,
    RetryFailed,
    Refresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Request {
    reference: AssetProductRef,
    handle: AssetHandleId,
    asset_type: TypeId,
    requested_at: u64,
    order: io_scheduler::Order,
    source_generation: u64,
    mode: RequestMode,
    min_admit_bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeLoading {
    source: Option<RuntimeAssetSource>,
    source_generation: u64,
    baseline: crate::AssetResidencyPolicy,
    registry: AssetLoaderRegistry,
    requests: BTreeMap<AssetHandleId, Request>,
    managed_only: BTreeMap<AssetHandleId, AssetProductRef>,
    touched: std::collections::BTreeSet<AssetHandleId>,
    external_residency: std::collections::BTreeSet<TypeId>,
    rejected_links: std::collections::HashMap<(TypeId, AssetProductRef, NpakEntryKind), AssetError>,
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
        install_loader(
            world,
            TypeId::of::<L::Asset>(),
            type_name::<L::Asset>(),
            RegisteredLoader(Arc::new(loader)),
        )?;
        world.init_resource::<Assets<L::Asset>>();
        Ok(self)
    }
}

#[inline(never)]
fn install_loader(
    world: &mut World,
    asset_type: TypeId,
    name: &'static str,
    loader: RegisteredLoader,
) -> Result<(), PluginError> {
    let mut server = world
        .get_resource_mut::<AssetServer>()
        .ok_or_else(missing_plugin)?;
    let loaders = &mut server.runtime.registry.loaders;
    if loaders.contains_key(&asset_type) {
        return Err(PluginError::SetupFailed {
            plugin: ASSET_PLUGIN_ID,
            message: format!("an asset loader is already registered for {name}"),
        });
    }
    Arc::make_mut(loaders).insert(asset_type, loader);
    Ok(())
}

/// Mounts a byte source for future requests and restarts unfinished loads with that source.
/// Published versions remain resident until their owner replaces or removes them. Failed first
/// loads can be requested against the new source using the same handles.
pub fn set_runtime_asset_source(
    world: &mut World,
    mut source: RuntimeAssetSource,
) -> Result<(), AssetLoadError> {
    managed::prune(world);
    let memory_ledger = world
        .get_resource::<crate::MemoryLedgerResource>()
        .map(|resource| resource.ledger().clone());
    let mut server = world
        .get_resource_mut::<AssetServer>()
        .ok_or(AssetLoadError::MissingPlugin)?;
    if server.runtime.source.as_ref() == Some(&source) {
        return Ok(());
    }
    source.reset_residency_cache();
    let mount_leases = Arc::new(server.leases().clone());
    source.backend().attach_lease_registry(&mount_leases);
    if let Some(ledger) = &memory_ledger {
        source.backend().attach_memory_ledger(ledger);
    }
    server.mount_leases = Some(mount_leases);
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
    let generation = server.runtime.source_generation;
    #[cfg(feature = "cooked-portable")]
    server.io.remount(generation);
    for request in server.runtime.requests.values_mut() {
        request.source_generation = generation;
        request.min_admit_bytes = 0;
    }
    server.runtime.rejected_links.clear();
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
        let deferred = world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
            let generation = world.resource::<AssetServer>().runtime_source_generation();
            states.reset_source_outcomes(generation, |id| runtime_asset_slot_revision(world, id))
        });
        let mut server = world.resource_mut::<AssetServer>();
        for handle in deferred {
            if let (Some(reference), Some(asset_type)) =
                (server.product(handle), server.claimed_type(handle))
            {
                if let Some(request) = server.runtime.requests.get_mut(&handle) {
                    request.mode = RequestMode::Refresh;
                    continue;
                }
                let order = server.io.order(IoPriority::Normal);
                server.runtime.requests.insert(
                    handle,
                    Request {
                        reference,
                        handle,
                        asset_type,
                        requested_at: AssetStates::removal_epoch(),
                        order,
                        source_generation: generation,
                        mode: RequestMode::Refresh,
                        min_admit_bytes: 0,
                    },
                );
            }
        }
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
/// shares its decode with the caller. This joins active work and must be called
/// outside the IO pool. Use the queued asset API during frame updates.
pub fn load_asset_sync<T: Asset>(
    world: &mut World,
    id: AssetId,
) -> Result<Handle<T>, AssetLoadError> {
    load_asset_product_sync(world, AssetProductRef::primary(id))
}

/// Publishes a typed product with the same identity used by asynchronous requests.
/// Like [load_asset_sync], this may wait for an active IO worker.
pub fn load_asset_product_sync<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Handle<T>, AssetLoadError> {
    load_sync(
        world,
        false,
        reference,
        Some(TypeId::of::<T>()),
        |server| server.load_product::<T>(reference),
        |handle| handle.id(),
    )
}

/// Refreshes a product from the current source while retaining its last usable value on error.
pub fn reload_asset_product_sync<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Handle<T>, AssetLoadError> {
    load_sync(
        world,
        true,
        reference,
        Some(TypeId::of::<T>()),
        |server| server.load_product::<T>(reference),
        |handle| handle.id(),
    )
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
    load_sync(
        world,
        false,
        reference,
        None,
        |server| {
            server
                .dependency_loader(reference)?
                .0
                .request(server, reference)
        },
        |id| *id,
    )
}

/// Evicts an unleased product from typed storage. The lease check and removal share one
/// reservation boundary, so concurrent lease acquisition cannot slip between them.
pub fn evict_runtime_asset<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Option<T>, AssetLoadError> {
    world.flush();
    publication_states(world)?;
    let server = world
        .get_resource::<AssetServer>()
        .ok_or(AssetLoadError::MissingPlugin)?;
    let Some(handle) = server.get_product_handle::<T>(reference) else {
        return Ok(None);
    };
    if !world
        .get_resource::<Assets<T>>()
        .is_some_and(|assets| assets.contains_id(handle.id()))
    {
        return Ok(None);
    }
    Ok(crate::plugin::evict(world, handle)?)
}

/// Checks that a runtime load still has a usable state and a value in its typed asset storage.
/// For source bytes, use [`RuntimeAssetSource::is_resident`].
#[must_use]
pub fn is_runtime_asset_resident(world: &World, id: AssetHandleId) -> bool {
    world
        .get_resource::<AssetStates>()
        .and_then(|states| states.published_version_in(world, id))
        .is_some()
}

/// Returns the exact current typed storage revision, including direct store mutations.
#[must_use]
pub fn runtime_asset_slot_revision(world: &World, id: AssetHandleId) -> Option<AssetSlotRevision> {
    loader_for_handle(world, id)?.0.slot_revision(world, id)
}

fn loader_for_handle(world: &World, id: AssetHandleId) -> Option<&RegisteredLoader> {
    let server = world.get_resource::<AssetServer>()?;
    server
        .runtime
        .registry
        .loaders
        .get(&server.claimed_type(id)?)
}

/// Whether runtime content has finished loading and has usable published values.
pub fn runtime_assets_ready(world: &World) -> bool {
    world
        .get_resource::<AssetServer>()
        .is_none_or(|server| server.runtime.requests.is_empty())
        && world
            .get_resource::<AssetRequests>()
            .is_none_or(|requests| !requests.has_pending())
        && world.get_resource::<AssetStates>().is_none_or(|states| {
            states.iter().all(|(id, state)| {
                states.published_version_in(world, id).is_some()
                    || matches!(state.load_state(), crate::LoadState::Removed)
            })
        })
}

/// Asset publication in `CoreStage::TaskUpdate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum AssetLoadSet {
    Publish,
    /// Refresh resident bindings before scene switches and new load requests.
    Refresh,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    app.init_resource::<pending::PendingLoads>()?;
    app.init_resource::<AssetRequests>()?;
    app.init_resource::<crate::residency::TypedResidency>()?;
    app.configure_sets(
        CoreStage::TaskUpdate,
        AssetLoadSet::Refresh.after(AssetLoadSet::Publish),
    )?;
    app.add_systems(
        CoreStage::TaskUpdate,
        update_loads.in_set(AssetLoadSet::Publish),
    )?;
    Ok(())
}

fn update_loads(world: &mut World) {
    world.resource::<AssetServer>().io.tick();
    publish_loads(world);
    managed::advance(world);
    sweep(world);
}

impl AssetServer {
    /// Baseline watermarks are never rewritten by pressure transitions.
    pub fn set_residency_policy(&mut self, policy: crate::AssetResidencyPolicy) {
        self.runtime.baseline = policy;
    }
    pub fn residency_policy(&self) -> crate::AssetResidencyPolicy {
        self.runtime.baseline
    }

    /// Transfers CPU typed residency governance for `T` to a dedicated domain governor
    /// (for example `WorldPartitionPlugin` governing `SceneAsset`), preventing dual eviction.
    pub fn claim_typed_residency<T: Asset>(&mut self) {
        self.runtime.external_residency.insert(TypeId::of::<T>());
    }

    #[must_use]
    pub fn is_typed_residency_externally_governed<T: Asset>(&self) -> bool {
        self.runtime.external_residency.contains(&TypeId::of::<T>())
    }
}

fn sweep(world: &mut World) {
    world.flush();
    if !world.resource::<AssetServer>().runtime.touched.is_empty() {
        let touches = std::mem::take(&mut world.resource_mut::<AssetServer>().runtime.touched);
        for id in touches {
            crate::residency::touch(world, id);
        }
    }
    let server = world.resource::<AssetServer>();
    let pressure = world
        .get_resource::<crate::MemoryLedgerResource>()
        .map(|ledger| ledger.pressure(nara_core::MemoryDomainClass::CpuLinear))
        .unwrap_or_default();
    let policy = crate::residency::effective(server.residency_policy(), pressure);
    if let Some(source) = server.runtime_source() {
        source.maintain_residency(policy);
    }
    crate::residency::sweep(world, policy);
}

pub(crate) fn evict_tracked(
    world: &mut World,
    id: AssetHandleId,
    slot: AssetSlotRevision,
    generation: u64,
) -> Option<bool> {
    world.flush();
    let server = world.get_resource::<AssetServer>()?;
    let asset_type = server.claimed_type(id)?;
    if server.runtime.external_residency.contains(&asset_type) {
        return None;
    }
    let loader = loader_for_handle(world, id)?.clone();
    let state = world.get_resource::<AssetStates>()?.state(id)?;
    if server.runtime_source_generation() != generation
        || state.published_source_generation() != generation
        || loader.0.slot_revision(world, id) != Some(slot)
        || state.published_value(Some(slot)).is_none()
    {
        return None;
    }
    if server.runtime.requests.contains_key(&id)
        || !matches!(state.load_state(), crate::LoadState::Loaded)
    {
        return Some(false);
    }
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    if pending::contains(world, id) {
        return Some(false);
    }
    Some(loader.0.evict(world, id))
}

fn publish_loads(world: &mut World) {
    managed::prune(world);
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    pending::publish_ready(world);
    let (source, requests, registry) = {
        let runtime = &world.resource::<AssetServer>().runtime;
        if runtime.requests.is_empty() {
            return;
        }
        let Some(source) = runtime.source.clone() else {
            return;
        };
        let registry = runtime.registry.clone();
        let requests = std::mem::take(&mut world.resource_mut::<AssetServer>().runtime.requests);
        (source, requests, registry)
    };
    let scheduler = world.resource::<AssetServer>().io.clone();
    let epoch = scheduler.epoch();
    let mut requests: Vec<_> = requests.into_values().collect();
    requests.sort_unstable_by_key(|r| r.order.rank(epoch));
    for request in requests {
        if !request.current_or_requeue(world) {
            scheduler.release_reservation(request.order);
            continue;
        }
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if source.project_import_watch_root().is_some()
            && !source.has_product_override(request.reference)
            && crate::watch::project_inputs_pending(
                world,
                &source,
                |input| matches!(input, crate::source::ProjectInput::Source(id) if *id == request.reference.source_id()),
            )
        {
            scheduler.release_reservation(request.order);
            pending::requeue(world, request);
            continue;
        }
        let Some(loader) = registry.loaders.get(&request.asset_type).cloned() else {
            scheduler.release_reservation(request.order);
            continue;
        };
        if !matches!(already_settled(world, request, &loader), Ok(false)) {
            scheduler.release_reservation(request.order);
            crate::residency::touch(world, request.handle);
            continue;
        }
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        if pending::contains(world, request.handle) {
            scheduler.release_reservation(request.order);
            continue;
        }
        let admission = catch_asset_load(request.reference, || {
            let root_bytes = io_scheduler::charge(&source, request.reference);
            let admit_bytes = root_bytes.max(request.min_admit_bytes);
            scheduler.admit_with_headroom(
                request.reference,
                root_bytes,
                admit_bytes,
                Some(request.order),
            )
        });
        let admission = match admission.transpose() {
            Some(result) => result,
            None => {
                pending::requeue(world, request);
                continue;
            }
        };
        let resident = is_runtime_asset_resident(world, request.handle);
        world
            .resource_mut::<AssetStates>()
            .set_loading(request.handle, resident);
        let _permit = match admission {
            Ok(permit) => permit,
            Err(error) => {
                scheduler.release_reservation(request.order);
                finish_async(world, request, LoadOutcome::failed(error));
                continue;
            }
        };
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        pending::spawn(
            world,
            request,
            source.clone(),
            loader,
            registry.clone(),
            _permit,
        );
        #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
        finish_async(
            world,
            request,
            loader.0.read(request, &source, &registry, _permit),
        );
    }
}

impl Request {
    fn current_or_requeue(self, world: &mut World) -> bool {
        if !world
            .resource::<AssetStates>()
            .request_is_current(self.handle, self.requested_at)
        {
            world.resource::<AssetServer>().io.cancel();
            return false;
        }
        if self.source_generation != world.resource::<AssetServer>().runtime_source_generation() {
            pending::requeue(world, self);
            return false;
        }
        true
    }
}

fn finish_async(world: &mut World, request: Request, outcome: LoadOutcome<DecodedAsset>) {
    if let Err(error) = finish(world, request, outcome)
        && !matches!(
            error,
            AssetLoadError::NotResident { .. }
                | AssetLoadError::IoBusy { .. }
                | AssetLoadError::Publish(AssetStateError::StaleCommit { .. })
        )
    {
        world
            .resource_mut::<AssetStates>()
            .record_load_error(request.handle, error.into_inner_load());
    }
}

fn finish(
    world: &mut World,
    mut request: Request,
    outcome: LoadOutcome<DecodedAsset>,
) -> Result<(), AssetLoadError> {
    let handle = request.handle;
    if !request.current_or_requeue(world) {
        return Err(AssetStateError::StaleCommit { id: handle }.into());
    }
    if let Err(AssetLoadError::IoBusy { reference }) = outcome.result {
        if let Some(required) = outcome.required_bytes {
            request.min_admit_bytes = request.min_admit_bytes.max(required);
        }
        pending::requeue(world, request);
        return Err(AssetLoadError::IoBusy { reference });
    }
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    let result = match &outcome.project {
        Some(project) => project.check_current().and(outcome.result),
        None => outcome.result,
    };
    #[cfg(not(all(feature = "authoring", feature = "hot-reload", any(unix, windows))))]
    let result = outcome.result;
    let result = result.and_then(|publish| publish(world));
    if result.is_err() && !request.current_or_requeue(world) {
        return Err(AssetStateError::StaleCommit { id: handle }.into());
    }
    if let Err(AssetLoadError::NotResident { reference }) = &result
        && publication_states(world).is_ok()
    {
        world
            .resource_mut::<AssetStates>()
            .defer_loading(handle, *reference);
    } else if let Err(error) = &result
        && publication_states(world).is_ok()
    {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        record_project_import_observations(world, handle, outcome.project, true);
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
#[path = "../tests/unit/runtime_reload.rs"]
mod tests;
