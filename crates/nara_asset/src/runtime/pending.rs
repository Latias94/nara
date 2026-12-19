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
    Asset, AssetError, AssetHandleId, AssetPath, AssetProductRef, AssetResidency, AssetServer,
    AssetStates, Assets, Handle, LoadState, NpakEntryKind,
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
    #[cfg(feature = "cooked-portable")]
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

    pub(crate) fn runtime_source(&self) -> Option<&crate::RuntimeAssetSource> {
        self.runtime.source.as_ref()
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
        self.enqueue_product(reference, true, false)
    }

    /// Whether a decode deferred on a cold source product can now make progress.
    #[must_use]
    pub fn can_resume_deferred_load(&self, state: &LoadState) -> bool {
        state.deferred_product().is_some_and(|reference| {
            self.runtime.source.as_ref().is_some_and(|source| {
                !matches!(
                    source.residency(reference, None),
                    AssetResidency::Cold(_) | AssetResidency::Unknown
                )
            })
        })
    }

    /// Gets the product handle, requesting it when the handle is only reserved or was removed.
    /// In-flight requests and completed load outcomes are reused.
    pub fn get_or_load_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        assets: Option<&Assets<T>>,
        states: Option<&AssetStates>,
    ) -> Result<Handle<T>, AssetError> {
        self.request_product(reference, assets, states, true, false)
    }

    pub(crate) fn request_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        assets: Option<&Assets<T>>,
        states: Option<&AssetStates>,
        check_kind: bool,
        retry_failed: bool,
    ) -> Result<Handle<T>, AssetError> {
        match self.product_request_status(reference, assets, states, retry_failed) {
            Ok(handle) => Ok(handle),
            Err(retry_failed) => self.enqueue_product(reference, check_kind, retry_failed),
        }
    }

    /// Returns the existing handle when it settles this request, or the next attempt's retry flag.
    pub(crate) fn product_request_status<T: Asset>(
        &self,
        reference: AssetProductRef,
        assets: Option<&Assets<T>>,
        states: Option<&AssetStates>,
        explicit_retry: bool,
    ) -> Result<Handle<T>, bool> {
        let mut retry_failed = explicit_retry;
        if let Some(handle) = self.get_product_handle(reference) {
            let id = handle.id();
            let state = states.and_then(|states| states.state(id));
            let lost_value = assets.is_some_and(|assets| assets.get(handle).is_none());
            let published = state.is_some_and(|state| state.usable_version().is_some());
            retry_failed |= lost_value && published;
            if self.runtime.requests.get(&id).is_some_and(|request| {
                (!retry_failed || request.retry_failed)
                    && states
                        .is_none_or(|states| states.request_is_current(id, request.requested_at))
            }) {
                return Ok(handle);
            }
            let settled = match state.map(|state| state.load_state()) {
                Some(LoadState::Loading) => true,
                Some(LoadState::Failed { .. }) => !retry_failed,
                Some(state @ LoadState::NotResident { .. }) => {
                    !explicit_retry && !self.can_resume_deferred_load(state)
                }
                Some(LoadState::Loaded) => !lost_value,
                Some(LoadState::Removed) => false,
                None => assets.is_some_and(|assets| assets.get(handle).is_some()),
            };
            if settled {
                return Ok(handle);
            }
        }
        Err(retry_failed)
    }

    /// Queues an exact, typed link from an already decoded asset. The loader verifies the kind
    /// during the read. The parent must declare the linked kind and its corresponding Rust type.
    pub fn load_linked_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        self.enqueue_product(reference, false, false)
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

    pub(crate) fn validate_pending_link<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        let key = (TypeId::of::<T>(), reference, expected);
        if let Some(error) = self.runtime.rejected_links.get(&key) {
            return Err(error.clone());
        }
        let result = self.validate_linked_product::<T>(reference, expected);
        if let Err(
            error @ (AssetError::WrongRuntimeProductKind { .. }
            | AssetError::UnknownRuntimeProductKind(_)),
        ) = &result
            && self
                .runtime
                .source
                .as_ref()
                .is_some_and(|source| source.backend().mode() == crate::RuntimeAssetMode::Cooked)
        {
            self.runtime.rejected_links.insert(key, error.clone());
        }
        result
    }

    fn enqueue_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        check_kind: bool,
        retry_failed: bool,
    ) -> Result<Handle<T>, AssetError> {
        self.check_product_loader(reference, check_kind, TypeId::of::<T>(), type_name::<T>())?;
        self.enqueue_validated_product(reference, retry_failed)
    }

    fn check_product_loader(
        &self,
        reference: AssetProductRef,
        check_kind: bool,
        asset_type: TypeId,
        name: &'static str,
    ) -> Result<(), AssetError> {
        let source = self
            .runtime
            .source
            .as_ref()
            .ok_or(AssetError::MissingRuntimeSource)?;
        let loader = self
            .runtime
            .registry
            .loaders
            .get(&asset_type)
            .ok_or(AssetError::MissingLoader(name))?;
        if (check_kind || source.backend().has_verified_product_kinds())
            && let Some(expected) = loader.0.cooked_kind()
        {
            source
                .backend()
                .validate_product_kind(reference, expected)?;
        }
        Ok(())
    }

    pub(crate) fn enqueue_validated_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        retry_failed: bool,
    ) -> Result<Handle<T>, AssetError> {
        let handle = self.reserve_product(reference)?;
        self.queue_request(reference, handle.id(), TypeId::of::<T>(), retry_failed);
        Ok(handle)
    }

    fn queue_request(
        &mut self,
        reference: AssetProductRef,
        handle: AssetHandleId,
        asset_type: TypeId,
        retry_failed: bool,
    ) {
        let previous = self.runtime.requests.get(&handle);
        let retry_failed = retry_failed || previous.is_some_and(|request| request.retry_failed);
        let refresh = previous.is_some_and(|request| request.refresh);
        self.runtime.requests.insert(
            handle,
            Request {
                reference,
                handle,
                asset_type,
                requested_at: AssetStates::removal_epoch(),
                retry_failed,
                refresh,
            },
        );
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
        self.dependency_loader(reference)?
            .0
            .request(self, reference)
    }

    pub(super) fn dependency_loader(
        &self,
        reference: AssetProductRef,
    ) -> Result<RegisteredLoader, AssetError> {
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
        self.runtime.registry.kind_loader(kind)
    }
}

pub(super) fn load_sync(
    world: &mut World,
    refresh: bool,
    request_load: impl FnOnce(&mut AssetServer) -> Result<AssetHandleId, AssetError>,
) -> Result<AssetHandleId, AssetLoadError> {
    publication_states(world)?;
    let (handle, request, source, loader, registry) = {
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
        (
            handle,
            request,
            source,
            loader,
            server.runtime.registry.clone(),
        )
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
    let outcome = task
        .map(nara_app::tasks::block_on)
        .filter(|_outcome| {
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            if let Some(project) = &_outcome.project {
                return project.check_current().is_ok() && !project.is_pending(world);
            }
            true
        })
        .unwrap_or_else(|| loader.0.read(request, &source, &registry));
    #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
    let outcome = loader.0.read(request, &source, &registry);
    finish(world, handle, outcome)?;
    Ok(handle)
}

pub(super) fn already_settled(
    world: &World,
    request: Request,
    loader: &RegisteredLoader,
) -> Result<bool, AssetLoadError> {
    if request.refresh {
        return Ok(false);
    }
    let Some(state) = world.resource::<AssetStates>().state(request.handle) else {
        return Ok(false);
    };
    if let LoadState::NotResident { reference } = state.load_state() {
        return if request.retry_failed
            || world
                .resource::<AssetServer>()
                .can_resume_deferred_load(state.load_state())
        {
            Ok(false)
        } else {
            Err(AssetLoadError::NotResident {
                reference: *reference,
            })
        };
    }
    if request.retry_failed && matches!(state.load_state(), LoadState::Failed { .. }) {
        return Ok(false);
    }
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

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
type Job = Task<LoadOutcome<DecodedAsset>>;

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[derive(Default, Resource)]
pub(super) struct PendingLoads {
    loads: BTreeMap<AssetHandleId, PendingLoad>,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
struct PendingLoad {
    request: Request,
    version: AssetVersion,
    task: Job,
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
    load.is_current(world).then_some(load.task)
}

#[cfg(any(
    all(feature = "tasks", not(target_arch = "wasm32")),
    all(feature = "authoring", feature = "hot-reload", any(unix, windows)),
))]
pub(super) fn requeue(world: &mut World, request: Request) {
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
    registry: AssetLoaderRegistry,
) {
    let version = world
        .resource::<AssetStates>()
        .version(request.handle)
        .unwrap_or(AssetVersion::ZERO);
    let task = io_pool().spawn(async move { loader.0.read(request, &source, &registry) });
    let mut pending = world.resource_mut::<PendingLoads>();
    pending.loads.insert(
        request.handle,
        PendingLoad {
            request,
            version,
            task,
        },
    );
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(super) fn publish_ready(world: &mut World) {
    if world.resource::<PendingLoads>().loads.is_empty() {
        return;
    }
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    let completed = world.resource_scope(|world, mut pending: Mut<PendingLoads>| {
        pending
            .loads
            .extract_if(.., |_, load| {
                !load.is_current(world) || load.task.is_finished()
            })
            .collect::<Vec<_>>()
    });
    for (handle, load) in completed {
        if !load.is_current(world) {
            continue;
        }
        if generation != world.resource::<AssetServer>().runtime_source_generation() {
            requeue(world, load.request);
            continue;
        }
        let outcome = block_on(load.task);
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if outcome
            .project
            .as_ref()
            .is_some_and(|project| project.check_current().is_err() || project.is_pending(world))
        {
            requeue(world, load.request);
            continue;
        }
        let _ = finish(world, handle, outcome);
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
