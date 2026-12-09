use std::any::{TypeId, type_name};
#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use std::collections::BTreeMap;

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use nara_app::tasks::{Task, block_on, io_pool};
use nara_core::AssetId;
use nara_ecs::World;
#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use nara_ecs::{Mut, Resource};

use crate::{
    Asset, AssetError, AssetHandleId, AssetPath, AssetProductRef, AssetServer, AssetStates, Assets,
    Handle, LoadState, NpakEntryKind,
};
#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use crate::{AssetVersion, RuntimeAssetSource};

use super::{
    AssetLoadError, AssetLoaderRegistry, RegisteredLoader, Request, finish, publication_states,
};
#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use super::{DecodedAsset, loader::LoadOutcome};

impl AssetServer {
    /// Returns an owned prefetch future without retaining a borrow of the ECS resource.
    /// After it resolves, a normal typed load can decode and publish the resident product.
    #[cfg(feature = "cooked")]
    pub fn prefetch_product(
        &self,
        reference: AssetProductRef,
        cancel: crate::SegmentCancellation,
    ) -> impl std::future::Future<Output = Result<(), AssetLoadError>> + Send + use<> {
        let source = self.runtime.source.clone();
        async move {
            source
                .ok_or(AssetError::MissingRuntimeSource)?
                .request_product(reference, &cancel)
                .await
        }
    }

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
        self.enqueue_product(reference, true)
    }

    /// Gets the product handle, requesting it when the handle is only reserved or was removed.
    /// In-flight requests and completed load outcomes are reused.
    pub fn get_or_load_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        assets: Option<&Assets<T>>,
        states: Option<&AssetStates>,
    ) -> Result<Handle<T>, AssetError> {
        if let Some(handle) = self.get_product_handle(reference)
            && (assets.is_some_and(|assets| assets.get(handle).is_some())
                || self.runtime.requests.contains_key(&handle.id())
                || states
                    .and_then(|states| states.state(handle.id()))
                    .is_some_and(|state| !matches!(state.load_state(), LoadState::Removed)))
        {
            return Ok(handle);
        }
        self.load_product(reference)
    }

    /// Queues an exact, typed link from an already decoded asset. The loader verifies the kind
    /// during the read. The parent must declare the linked kind and its corresponding Rust type.
    pub fn load_linked_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        self.enqueue_product(reference, false)
    }

    /// Preflights a link using any available kind index and its Rust type claim.
    /// Unindexed sources defer byte validation to the typed loader.
    pub fn validate_linked_product<T: Asset>(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        let source = self
            .runtime
            .source
            .as_ref()
            .ok_or(AssetError::MissingRuntimeSource)?;
        if !self.runtime.registry.contains::<T>() {
            return Err(AssetError::MissingLoader(type_name::<T>()));
        }
        let backend = source.backend();
        let actual = backend
            .product_kind(reference)
            .map_err(|error| error.into_kind_request(reference))?;
        if actual.is_none() && backend.has_product_kind_index() {
            return Err(AssetError::UnknownRuntimeProductKind(reference));
        }
        if let Some(actual) = actual.filter(|&actual| actual != expected) {
            return Err(AssetError::WrongRuntimeProductKind {
                reference,
                expected,
                actual,
            });
        }
        self.validate_product_type::<T>(reference)
    }

    fn enqueue_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        check_kind: bool,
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
        if (check_kind || source.backend().has_verified_product_kinds())
            && let Some(expected) = loader.0.cooked_kind()
        {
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

    /// Requests a product using the unique registered loader for its exact kind.
    pub fn load_product_dependency(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError> {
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

pub(super) fn load_sync(
    world: &mut World,
    refresh: bool,
    request_load: impl FnOnce(&mut AssetServer) -> Result<AssetHandleId, AssetError>,
) -> Result<AssetHandleId, AssetLoadError> {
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
    let task = take_current(world, handle).filter(|_| !refresh);
    let resident = loader.0.is_resident(world, handle);
    world
        .resource_mut::<AssetStates>()
        .set_loading(handle, resident);
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    let result = task
        .map_or_else(
            || loader.0.read(request, &source),
            nara_app::tasks::block_on,
        )
        .result;
    #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
    let result = loader.0.read(request, &source).result;
    finish(world, handle, result)?;
    Ok(handle)
}

pub(super) fn already_settled(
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

#[cfg(all(
    feature = "tasks",
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows),
    not(target_arch = "wasm32")
))]
pub(crate) fn invalidate_pending_project_imports(world: &mut World) {
    if let Some(mut pending) = world.get_resource_mut::<PendingLoads>() {
        pending.bump_watch_epoch();
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
type Job = Task<LoadOutcome<DecodedAsset>>;

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[derive(Default, Resource)]
pub(super) struct PendingLoads {
    loads: BTreeMap<AssetHandleId, PendingLoad>,
    watch_epoch: u64,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
impl PendingLoads {
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    pub(super) fn bump_watch_epoch(&mut self) {
        self.watch_epoch = self.watch_epoch.wrapping_add(1);
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
struct PendingLoad {
    request: Request,
    version: AssetVersion,
    watch_epoch: u64,
    // A decode that consulted the old catalogue waits here for a fresh attempt.
    task: Option<Job>,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
impl PendingLoad {
    fn is_current(&self, world: &World) -> bool {
        world
            .resource::<AssetStates>()
            .state(self.request.handle)
            .is_some_and(|state| {
                state.version() == self.version && matches!(state.load_state(), LoadState::Loading)
            })
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(super) fn contains(world: &World, handle: AssetHandleId) -> bool {
    world.resource::<PendingLoads>().loads.contains_key(&handle)
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(super) fn take_current(world: &mut World, handle: AssetHandleId) -> Option<Job> {
    let mut pending = world.get_resource_mut::<PendingLoads>()?;
    let load = pending.loads.remove(&handle)?;
    if load.watch_epoch != pending.watch_epoch || !load.is_current(world) {
        return None;
    }
    load.task
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
fn requeue(world: &mut World, request: Request) {
    world
        .resource_mut::<AssetServer>()
        .runtime
        .requests
        .entry(request.handle)
        .or_insert(request);
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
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

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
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
            task: Some(task),
        },
    );
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(super) fn publish_ready(world: &mut World) {
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    let catalogue_pending = crate::watch::project_import_catalogue_pending(world);
    #[cfg(not(all(feature = "authoring", feature = "hot-reload", any(unix, windows))))]
    let catalogue_pending = false;
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    let completed = world.resource_scope(|world, mut pending: Mut<PendingLoads>| {
        pending
            .loads
            .extract_if(.., |_, load| {
                !load.is_current(world)
                    || load
                        .task
                        .as_ref()
                        .map_or(!catalogue_pending, Task::is_finished)
            })
            .collect::<Vec<_>>()
    });
    for (handle, mut load) in completed {
        if !load.is_current(world) {
            continue;
        }
        if generation != world.resource::<AssetServer>().runtime_source_generation() {
            requeue(world, load.request);
            continue;
        }
        let Some(task) = load.task.take() else {
            requeue(world, load.request);
            continue;
        };
        let outcome = block_on(task);
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if outcome.used_project_catalogue {
            if catalogue_pending {
                world
                    .resource_mut::<PendingLoads>()
                    .loads
                    .insert(handle, load);
                continue;
            }
            if load.watch_epoch != world.resource::<PendingLoads>().watch_epoch {
                requeue(world, load.request);
                continue;
            }
        }
        let _ = finish(world, handle, outcome.result);
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[cfg(test)]
#[test]
fn completed_worker_cannot_overwrite_a_newer_publication() {
    use std::time::{Duration, Instant};

    use nara_app::App;

    use crate::{
        AssetAppExt, AssetLoadContext, AssetLoader, Assets, NpakEntryKind, RuntimeAssetMode,
    };

    struct Bytes;
    impl AssetLoader for Bytes {
        type Asset = Vec<u8>;
        type Error = std::convert::Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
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
        .as_ref()
        .unwrap()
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
