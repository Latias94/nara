use std::any::{TypeId, type_name};
#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use std::collections::BTreeMap;

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use nara_app::tasks::{Task, io_pool};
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
    AssetLoadError, AssetLoaderRegistry, RegisteredLoader, Request, RequestMode, finish,
    publication_states,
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
        self.prefetch_prioritized(
            reference,
            cancel,
            self.io.order(super::IoPriority::Normal),
            false,
        )
    }

    #[cfg(feature = "cooked-portable")]
    pub(super) fn prefetch_prioritized(
        &self,
        reference: AssetProductRef,
        cancel: crate::SegmentCancellation,
        order: super::io_scheduler::Order,
        frame_bound: bool,
    ) -> impl std::future::Future<Output = Result<(), AssetLoadError>> + Send + use<> {
        let source = self.runtime.source.clone();
        let scheduler = self.io.clone();
        let generation = self.runtime_source_generation();
        async move {
            let source = source.ok_or(AssetError::MissingRuntimeSource)?;
            let _permit = scheduler
                .prefetch(reference, &source, order, frame_bound, &cancel, generation)
                .await?;
            let result = source.request_product(reference, &cancel).await;
            if cancel.is_cancelled() {
                return Err(crate::SegmentError::Cancelled.into());
            }
            result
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
        self.enqueue_product(reference, true, RequestMode::Load)
    }

    pub fn load_product_with_priority<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        priority: super::IoPriority,
    ) -> Result<Handle<T>, AssetError> {
        self.check_product_loader(reference, true, TypeId::of::<T>(), type_name::<T>())?;
        self.enqueue_attempt(reference, RequestMode::Load, false, priority)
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
            Ok(handle) => {
                self.retain_standalone(handle.id());
                Ok(handle)
            }
            Err(mode) => self.enqueue_product(reference, check_kind, mode),
        }
    }

    /// Returns the existing handle when it settles this request, or the next attempt's mode.
    pub(crate) fn product_request_status<T: Asset>(
        &self,
        reference: AssetProductRef,
        assets: Option<&Assets<T>>,
        states: Option<&AssetStates>,
        explicit_retry: bool,
    ) -> Result<Handle<T>, RequestMode> {
        let mut retry_failed = explicit_retry;
        if let Some(handle) = self.get_product_handle(reference) {
            let id = handle.id();
            let state = states.and_then(|states| states.state(id));
            let actual = assets
                .filter(|store| store.contains(handle))
                .map(|store| store.slot_revision(handle));
            let lost_value = state
                .and_then(|state| state.published_value(actual))
                .is_none();
            let published = state.is_some_and(|state| state.usable_version().is_some());
            retry_failed |= lost_value && published;
            if self.runtime.requests.get(&id).is_some_and(|request| {
                (!retry_failed || request.mode >= RequestMode::RetryFailed)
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
                None => false,
            };
            if settled {
                return Ok(handle);
            }
        }
        Err(if retry_failed {
            RequestMode::RetryFailed
        } else {
            RequestMode::Load
        })
    }

    /// Queues an exact, typed link from an already decoded asset. The loader verifies the kind
    /// during the read. The parent must declare the linked kind and its corresponding Rust type.
    pub fn load_linked_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        self.enqueue_product(reference, false, RequestMode::Load)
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
        if let Some(kind) = backend.import_kind(reference) {
            if let Some(actual) = kind.filter(|&actual| actual != expected) {
                return Err(AssetError::WrongRuntimeProductKind {
                    reference,
                    expected,
                    actual,
                });
            }
            return self.validate_product_type::<T>(reference);
        }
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

    pub(super) fn enqueue_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        check_kind: bool,
        mode: RequestMode,
    ) -> Result<Handle<T>, AssetError> {
        self.check_product_loader(reference, check_kind, TypeId::of::<T>(), type_name::<T>())?;
        self.enqueue_validated_product(reference, mode)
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
        if let Some(expected) = loader.0.cooked_kind()
            && (expected == NpakEntryKind::Video
                || check_kind
                || source.backend().has_verified_product_kinds())
        {
            if expected != NpakEntryKind::Video
                && let Some(kind) = source.backend().import_kind(reference)
            {
                if let Some(actual) = kind.filter(|&actual| actual != expected) {
                    return Err(AssetError::WrongRuntimeKind {
                        id: reference.source_id(),
                        expected,
                        actual,
                    });
                }
            } else {
                source
                    .backend()
                    .validate_product_kind(reference, expected)?;
            }
        }
        Ok(())
    }

    pub(crate) fn enqueue_validated_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        mode: RequestMode,
    ) -> Result<Handle<T>, AssetError> {
        self.enqueue_attempt(reference, mode, false, super::IoPriority::Normal)
    }

    pub(crate) fn retain_standalone(&mut self, id: AssetHandleId) {
        self.runtime.managed_only.remove(&id);
        self.runtime.touched.insert(id);
    }

    pub(super) fn enqueue_managed<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        check: bool,
        joining: bool,
        priority: super::IoPriority,
    ) -> Result<Handle<T>, AssetError> {
        if check {
            self.check_product_loader(reference, true, TypeId::of::<T>(), type_name::<T>())?;
        }
        self.enqueue_attempt(reference, RequestMode::RetryInitial, !joining, priority)
    }

    fn enqueue_attempt<T: Asset>(
        &mut self,
        reference: AssetProductRef,
        mode: RequestMode,
        managed: bool,
        priority: super::IoPriority,
    ) -> Result<Handle<T>, AssetError> {
        let handle = self.reserve_product(reference)?;
        let id = handle.id();
        if !managed {
            self.runtime.managed_only.remove(&id);
        } else if !self.runtime.requests.contains_key(&id) {
            self.runtime.managed_only.insert(id, reference);
        }
        let requests = &mut self.runtime.requests;
        let mut order = self.io.order(priority);
        let mut min_admit_bytes = 0;
        let mode = requests.get(&id).map_or(mode, |queued| {
            order.merge(queued.order);
            min_admit_bytes = queued.min_admit_bytes;
            mode.max(queued.mode)
        });
        requests.insert(
            id,
            Request {
                reference,
                handle: id,
                order,
                asset_type: TypeId::of::<T>(),
                requested_at: AssetStates::removal_epoch(),
                source_generation: self.runtime.source_generation,
                mode,
                min_admit_bytes,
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
        // Untyped requests need the Rust type before they can return a handle.
        // Resolve known primary kinds directly and admit only an unavoidable import.
        let source = self
            .runtime_source()
            .ok_or(AssetError::MissingRuntimeSource)?;
        let loader = match source.backend().import_kind(reference) {
            Some(Some(kind)) => self.runtime.registry.kind_loader(kind)?,
            Some(None) => {
                let bytes = super::io_scheduler::charge(source, reference);
                let _permit = self
                    .io
                    .admit(reference, bytes, None)
                    .and_then(|permit| permit.ok_or(AssetLoadError::IoBusy { reference }))
                    .map_err(|error| error.into_kind_request(reference))?;
                self.dependency_loader(reference)?
            }
            None => self.dependency_loader(reference)?,
        };
        loader.0.request(self, reference)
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

pub(super) fn load_sync<T>(
    world: &mut World,
    refresh: bool,
    reference: AssetProductRef,
    typed: Option<TypeId>,
    request_load: impl FnOnce(&mut AssetServer) -> Result<T, AssetError>,
    handle_id: impl FnOnce(&T) -> AssetHandleId,
) -> Result<T, AssetLoadError> {
    publication_states(world)?;
    let mut admitted = None;
    let (result, request, source, loader, registry) = {
        let mut server = world
            .get_resource_mut::<AssetServer>()
            .ok_or(AssetLoadError::MissingPlugin)?;
        // For a first synchronous claim, validate imported kinds under the same
        // permit as the decode. A mismatch must not claim the UUID.
        if let Some(source) = server.runtime_source()
            && source.backend().import_kind(reference).is_some()
            && (typed.is_none() || server.product_handle_id(reference).is_none())
        {
            let bytes = super::io_scheduler::charge(source, reference);
            admitted = server.io.admit(reference, bytes, None)?;
            if admitted.is_some() {
                if let Some(expected) = typed
                    .and_then(|ty| server.runtime.registry.loaders.get(&ty))
                    .and_then(|loader| loader.0.cooked_kind())
                {
                    source
                        .backend()
                        .validate_product_kind(reference, expected)?;
                }
            } else if typed.is_none() {
                return Err(AssetLoadError::IoBusy { reference });
            }
        }
        let result = request_load(&mut server)?;
        let handle = handle_id(&result);
        let runtime = &mut server.runtime;
        let request = runtime
            .requests
            .remove(&handle)
            .ok_or(AssetLoadError::MissingPlugin)?;
        let source = runtime
            .source
            .clone()
            .ok_or(AssetError::MissingRuntimeSource)?;
        let registry = runtime.registry.clone();
        let loader = registry
            .loaders
            .get(&request.asset_type)
            .ok_or(AssetLoadError::MissingPlugin)?
            .clone();
        (result, request, source, loader, registry)
    };
    let handle = request.handle;
    let mut request = if refresh {
        Request {
            mode: RequestMode::Refresh,
            ..request
        }
    } else {
        request
    };
    let scheduler = world.resource::<AssetServer>().io.clone();
    if !request.current_or_requeue(world) {
        scheduler.release_reservation(request.order);
        return Err(crate::AssetStateError::StaleCommit { id: handle }.into());
    }
    let settled = already_settled(world, request, &loader);
    if !matches!(settled, Ok(false)) {
        scheduler.release_reservation(request.order);
        settled?;
        crate::residency::touch(world, handle);
        return Ok(result);
    }
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    // Only the explicit synchronous API joins an existing worker. Take the job
    // out of the World first so no resource borrow spans the wait.
    let completed = take_current(world, handle)
        .map(|job| {
            // Release any pre-admitted permit before waiting on an already-admitted
            // worker so the worker cannot hit self-inflicted IoBusy on dependencies.
            drop(admitted.take());
            nara_app::tasks::block_on(job)
        })
        .filter(|_outcome| {
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            if !refresh && let Some(project) = &_outcome.project {
                return project.check_current().is_ok() && !project.is_pending(world);
            }
            !refresh
        });
    #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
    let completed = None;
    let outcome = if let Some(completed) = completed {
        completed
    } else {
        let admission = super::catch_asset_load(request.reference, || {
            let root_bytes = super::io_scheduler::charge(&source, request.reference);
            let admit_bytes = root_bytes.max(request.min_admit_bytes);
            if let Some(permit) = admitted.take() {
                if admit_bytes <= permit.reserved_bytes() {
                    return Ok(Some(permit));
                }
                drop(permit);
            }
            world.resource::<AssetServer>().io.admit_with_headroom(
                request.reference,
                root_bytes,
                admit_bytes,
                None,
            )
        });
        match admission {
            Ok(Some(permit)) => loader.0.read(request, &source, &registry, permit),
            Ok(None) => {
                requeue(world, request);
                return Err(AssetLoadError::IoBusy {
                    reference: request.reference,
                });
            }
            Err(error) => super::LoadOutcome::failed(error),
        }
    };
    if let Err(AssetLoadError::IoBusy { reference }) = outcome.result {
        if let Some(required) = outcome.required_bytes {
            request.min_admit_bytes = request.min_admit_bytes.max(required);
        }
        requeue(world, request);
        return Err(AssetLoadError::IoBusy { reference });
    }
    scheduler.release_reservation(request.order);
    let resident = super::is_runtime_asset_resident(world, handle);
    world
        .resource_mut::<AssetStates>()
        .set_loading(handle, resident);
    if let Err(error) = finish(world, request, outcome) {
        // A managed subscriber may be waiting on the same queued request.
        if let AssetLoadError::IoAdmission {
            reference,
            estimated_bytes,
            limits,
        } = error
        {
            world.resource_mut::<AssetStates>().record_load_error(
                handle,
                AssetLoadError::IoAdmission {
                    reference,
                    estimated_bytes,
                    limits,
                },
            );
        }
        return Err(error);
    }
    Ok(result)
}

pub(super) fn already_settled(
    world: &World,
    request: Request,
    loader: &RegisteredLoader,
) -> Result<bool, AssetLoadError> {
    if request.mode == RequestMode::Refresh {
        return Ok(false);
    }
    let Some(state) = world.resource::<AssetStates>().state(request.handle) else {
        return Ok(false);
    };
    let resident = || {
        state
            .published_value(loader.0.slot_revision(world, request.handle))
            .is_some()
    };
    match (request.mode, state.load_state()) {
        (RequestMode::RetryInitial, _) => Ok(resident()),
        (RequestMode::Load, LoadState::NotResident { reference })
            if !world
                .resource::<AssetServer>()
                .can_resume_deferred_load(state.load_state()) =>
        {
            Err(AssetLoadError::NotResident {
                reference: *reference,
            })
        }
        (_, LoadState::NotResident { .. })
        | (RequestMode::RetryFailed, LoadState::Failed { .. }) => Ok(false),
        (_, LoadState::Failed { message }) if state.usable_version().is_none() => {
            Err(AssetLoadError::PreviouslyFailed {
                reference: request.reference,
                message: message.clone(),
            })
        }
        _ => Ok(resident()),
    }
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
    slot: Option<crate::AssetSlotRevision>,
    task: Job,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
impl PendingLoad {
    fn is_current(&self, world: &mut World) -> bool {
        let current = world
            .resource::<AssetStates>()
            .state(self.request.handle)
            .is_some_and(|state| {
                state.version() == self.version && matches!(state.load_state(), LoadState::Loading)
            });
        if current
            && super::loader_for_handle(world, self.request.handle)
                .and_then(|loader| loader.0.slot_snapshot(world, self.request.handle))
                != self.slot
        {
            world
                .resource_mut::<AssetStates>()
                .abandon_unpublished(self.request.handle);
            return false;
        }
        current
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(super) fn contains(world: &World, handle: AssetHandleId) -> bool {
    world.resource::<PendingLoads>().loads.contains_key(&handle)
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
fn take_current(world: &mut World, handle: AssetHandleId) -> Option<Job> {
    let mut pending = world.get_resource_mut::<PendingLoads>()?;
    let load = pending.loads.remove(&handle)?;
    (load.is_current(world)
        && load.request.source_generation
            == world.resource::<AssetServer>().runtime_source_generation())
    .then_some(load.task)
}

pub(super) fn mark_queued_reload(world: &mut World, handle: AssetHandleId) {
    if world
        .resource::<AssetStates>()
        .state(handle)
        .is_some_and(|s| matches!(s.load_state(), LoadState::Removed))
    {
        world
            .resource_mut::<AssetStates>()
            .set_loading(handle, false);
    }
}

pub(super) fn requeue(world: &mut World, mut request: Request) {
    if !world
        .resource::<AssetStates>()
        .request_is_current(request.handle, request.requested_at)
    {
        return;
    }
    mark_queued_reload(world, request.handle);
    let mut server = world.resource_mut::<AssetServer>();
    let generation = server.runtime_source_generation();
    if request.source_generation != generation {
        request.source_generation = generation;
        request.min_admit_bytes = 0;
    }
    server
        .runtime
        .requests
        .entry(request.handle)
        .and_modify(|queued| {
            queued.mode = queued.mode.max(request.mode);
            queued.order.merge(request.order);
            queued.min_admit_bytes = queued.min_admit_bytes.max(request.min_admit_bytes);
        })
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
    permit: super::io_scheduler::Permit,
) {
    let version = world
        .resource::<AssetStates>()
        .version(request.handle)
        .unwrap_or(AssetVersion::ZERO);
    let slot = loader.0.slot_snapshot(world, request.handle);
    let task = io_pool().spawn(async move { loader.0.read(request, &source, &registry, permit) });
    let mut pending = world.resource_mut::<PendingLoads>();
    pending.loads.insert(
        request.handle,
        PendingLoad {
            request,
            version,
            slot,
            task,
        },
    );
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(super) fn publish_ready(world: &mut World) {
    if world.resource::<PendingLoads>().loads.is_empty() {
        return;
    }
    world.flush();
    let completed = world.resource_scope(|world, mut pending: Mut<PendingLoads>| {
        pending
            .loads
            .extract_if(.., |_, load| {
                !load.is_current(world) || load.task.is_finished()
            })
            .collect::<Vec<_>>()
    });
    for (_, load) in completed {
        publish_one(world, load);
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
fn publish_one(world: &mut World, mut load: PendingLoad) {
    world.flush();
    if !load.is_current(world) || !load.request.current_or_requeue(world) {
        return;
    }
    let Some(outcome) = super::poll_task(&mut load.task) else {
        world
            .resource_mut::<PendingLoads>()
            .loads
            .entry(load.request.handle)
            .or_insert(load);
        return;
    };
    if matches!(outcome.result, Err(AssetLoadError::IoBusy { .. })) {
        if let Some(required) = outcome.required_bytes {
            load.request.min_admit_bytes = load.request.min_admit_bytes.max(required);
        }
        requeue(world, load.request);
        return;
    }
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    if outcome
        .project
        .as_ref()
        .is_some_and(|project| project.check_current().is_err() || project.is_pending(world))
    {
        load.request.min_admit_bytes = 0;
        requeue(world, load.request);
        return;
    }
    super::finish_async(world, load.request, outcome);
}

#[cfg(all(test, feature = "tasks", not(target_arch = "wasm32")))]
#[path = "../../tests/unit/pending.rs"]
mod tests;
