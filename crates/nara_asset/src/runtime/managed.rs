//! Typed subscriptions driven by the normal asset publication stage.
use crate::{
    Asset, AssetId, AssetLease, AssetLoadError, AssetProductRef, AssetServer, AssetStates, Handle,
    LoadState, is_runtime_asset_resident,
};
use nara_ecs::{Resource, World};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use AssetRequestStatus::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AssetRequestId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetRequestProgress {
    /// The root or the exact dependency that deferred its decode.
    pub blocking_product: AssetProductRef,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("asset request {id:?} for {product} blocked by {blocking_product}: {source}")]
pub struct AssetRequestError {
    pub id: AssetRequestId,
    pub product: AssetProductRef,
    pub blocking_product: AssetProductRef,
    pub source: Arc<AssetLoadError>,
}

#[derive(Debug)]
pub enum AssetRequestStatus<T> {
    Pending(AssetRequestProgress),
    Ready(Handle<T>),
    Failed(AssetRequestError),
    Cancelled,
}

fn pending<T>(blocking_product: AssetProductRef) -> AssetRequestStatus<T> {
    Pending(AssetRequestProgress { blocking_product })
}

/// Retain this ticket to keep the request alive and its published product pinned.
/// Cancellation releases this consumer only. Shared typed loads can still publish.
#[must_use]
pub struct AssetRequest<T> {
    id: AssetRequestId,
    state: Arc<Mutex<State<T>>>,
}

struct State<T> {
    status: AssetRequestStatus<T>,
    revision: Option<crate::AssetSlotRevision>,
    _pin: Option<AssetLease>,
    handle: Option<Handle<T>>,
    #[cfg(feature = "cooked-portable")]
    prefetches: super::AssetPrefetches,
}

impl<T> State<T> {
    fn new(status: AssetRequestStatus<T>) -> Self {
        Self {
            status,
            revision: None,
            _pin: None,
            handle: None,
            #[cfg(feature = "cooked-portable")]
            prefetches: Default::default(),
        }
    }
}

impl<T> AssetRequest<T> {
    pub fn id(&self) -> AssetRequestId {
        self.id
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Historical completion. A later mutation or reload does not change this
    /// result. Use [Self::is_resident] before relying on the completed value.
    pub fn status(&self) -> AssetRequestStatus<T> {
        match &self.lock().status {
            Pending(progress) => Pending(*progress),
            Ready(handle) => Ready(*handle),
            Failed(error) => Failed(error.clone()),
            Cancelled => Cancelled,
        }
    }

    /// Whether the exact publication returned by this ticket is still live.
    pub fn is_resident(&self, world: &World) -> bool {
        let (id, revision) = {
            let state = self.lock();
            let (Ready(handle), Some(revision)) = (&state.status, state.revision) else {
                return false;
            };
            (handle.id(), revision)
        };
        is_runtime_asset_resident(world, id)
            && super::runtime_asset_slot_revision(world, id) == Some(revision)
    }

    pub fn cancel(&self) -> bool {
        let mut state = self.lock();
        if !matches!(state.status, Pending(_)) {
            return false;
        }
        let previous = std::mem::replace(&mut *state, State::new(Cancelled));
        drop(state);
        drop(previous);
        true
    }
}

type Advance = Box<dyn FnMut(&mut World) -> bool + Send + Sync>;

struct Subscriber {
    product: AssetProductRef,
    pending: Box<dyn Fn() -> bool + Send + Sync>,
    advance: Advance,
}

#[derive(Resource, Default)]
pub struct AssetRequests {
    next: u64,
    active: Vec<Subscriber>,
    live_products: HashSet<AssetProductRef>,
}

impl AssetRequests {
    pub(super) fn has_pending(&self) -> bool {
        self.active.iter().any(|subscriber| (subscriber.pending)())
    }

    pub fn request<T: Asset>(&mut self, id: AssetId) -> AssetRequest<T> {
        self.request_product(AssetProductRef::primary(id))
    }

    pub fn request_product<T: Asset>(&mut self, product: AssetProductRef) -> AssetRequest<T> {
        self.request_product_with_priority(product, super::IoPriority::Normal)
    }

    pub fn request_product_with_priority<T: Asset>(
        &mut self,
        product: AssetProductRef,
        priority: super::IoPriority,
    ) -> AssetRequest<T> {
        self.next += 1;
        let id = AssetRequestId(self.next);
        let state = Arc::new(Mutex::new(State::new(pending(product))));
        let weak = Arc::downgrade(&state);
        let live = weak.clone();
        self.active.push(Subscriber {
            product,
            pending: Box::new(move || {
                live.upgrade().is_some_and(|state| {
                    matches!(
                        state.lock().unwrap_or_else(PoisonError::into_inner).status,
                        Pending(_)
                    )
                })
            }),
            advance: Box::new(move |world| {
                let Some(shared) = weak.upgrade() else {
                    return false;
                };
                // Transport callbacks and destructors may inspect or cancel this same ticket.
                let mut work = {
                    let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    let Pending(progress) = state.status else {
                        return false;
                    };
                    std::mem::replace(&mut *state, State::new(Pending(progress)))
                };
                if let Err(source) = work.poll(world, product, priority)
                    && let Pending(progress) = work.status
                {
                    work = State::new(Failed(AssetRequestError {
                        id,
                        product,
                        blocking_product: source
                            .blocking_product()
                            .unwrap_or(progress.blocking_product),
                        source,
                    }));
                }
                let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(state.status, Cancelled) {
                    return false;
                }
                std::mem::swap(&mut *state, &mut work);
                matches!(state.status, Pending(_))
            }),
        });
        AssetRequest { id, state }
    }
}

impl<T: Asset> State<T> {
    fn poll(
        &mut self,
        world: &mut World,
        product: AssetProductRef,
        priority: super::IoPriority,
    ) -> Result<(), Arc<AssetLoadError>> {
        let server = world.resource::<AssetServer>();
        #[cfg(feature = "cooked-portable")]
        if self.prefetches.reset_if_remounted(server) {
            self.status = pending(product);
        }
        let handle = match self.handle.or_else(|| server.get_product_handle(product)) {
            Some(handle) if is_runtime_asset_resident(world, handle.id()) => {
                *self = Self {
                    revision: super::runtime_asset_slot_revision(world, handle.id()),
                    _pin: Some(server.acquire_lease_closure(product)),
                    ..Self::new(Ready(handle))
                };
                return Ok(());
            }
            Some(handle) if self.handle.is_some() => handle,
            _ => {
                let joining = server
                    .get_product_handle::<T>(product)
                    .is_some_and(|handle| {
                        !server.runtime.managed_only.contains_key(&handle.id())
                            && world
                                .resource::<AssetStates>()
                                .state(handle.id())
                                .is_some_and(|state| {
                                    matches!(
                                        state.load_state(),
                                        LoadState::Loading | LoadState::NotResident { .. }
                                    )
                                })
                    });
                self._pin = Some(server.acquire_lease(product));
                let handle = world
                    .resource_mut::<AssetServer>()
                    .enqueue_managed::<T>(product, true, joining, priority)
                    .map_err(AssetLoadError::from)?;
                super::pending::mark_queued_reload(world, handle.id());
                self.handle = Some(handle);
                return Ok(());
            }
        };
        // A project scan can leave the previous outcome visible until this attempt starts.
        if server.runtime.requests.contains_key(&handle.id()) {
            return Ok(());
        }
        let states = world.resource::<AssetStates>();
        match states.state(handle.id()).map(|s| s.load_state()) {
            None | Some(LoadState::Loaded | LoadState::Removed) => {
                return Err(AssetLoadError::NotFound { reference: product }.into());
            }
            Some(LoadState::Failed { message }) => {
                return Err(states.load_error(handle.id()).unwrap_or_else(|| {
                    Arc::new(AssetLoadError::PreviouslyFailed {
                        reference: product,
                        message: message.clone(),
                    })
                }));
            }
            Some(LoadState::NotResident { reference }) => {
                let cold = *reference;
                self.status = pending(cold);
                #[cfg(feature = "cooked-portable")]
                if self
                    .prefetches
                    .advance_with_priority(world, cold, priority)?
                {
                    let joining = !world
                        .resource::<AssetServer>()
                        .runtime
                        .managed_only
                        .contains_key(&handle.id());
                    world
                        .resource_mut::<AssetServer>()
                        .enqueue_managed::<T>(product, false, joining, priority)
                        .map_err(AssetLoadError::from)?;
                    self.status = pending(product);
                }
                #[cfg(not(feature = "cooked-portable"))]
                return Err(AssetLoadError::NotResident { reference: cold }.into());
            }
            Some(LoadState::Loading) => {}
        }
        Ok(())
    }
}

pub(super) fn advance(world: &mut World) {
    if !world.resource::<AssetRequests>().active.is_empty() {
        world.resource_scope(|world, mut requests: nara_ecs::Mut<AssetRequests>| {
            requests
                .active
                .retain_mut(|subscriber| (subscriber.advance)(world));
        });
    }
    prune(world);
}

pub(super) fn prune(world: &mut World) {
    if world
        .get_resource::<AssetServer>()
        .is_none_or(|server| server.runtime.managed_only.is_empty())
        || !world.contains_resource::<AssetRequests>()
        || !world.contains_resource::<AssetStates>()
    {
        return;
    }
    {
        let mut requests = world.resource_mut::<AssetRequests>();
        let AssetRequests {
            active,
            live_products,
            ..
        } = &mut *requests;
        live_products.clear();
        for subscriber in active.iter() {
            if !live_products.contains(&subscriber.product) && (subscriber.pending)() {
                live_products.insert(subscriber.product);
            }
        }
    }
    let finished = {
        let requests = world.resource::<AssetRequests>();
        let server = world.resource::<AssetServer>();
        let states = world.resource::<AssetStates>();
        server
            .runtime
            .managed_only
            .iter()
            .filter_map(|(&id, &product)| {
                let live = requests.live_products.contains(&product);
                let state = states.state(id).map(|s| s.load_state());
                // managed_only spans both the waiting queue and PendingLoads. Revoking
                // the Loading state invalidates publication and restart together.
                let pending = server.runtime.requests.contains_key(&id)
                    || matches!(
                        state,
                        Some(LoadState::Loading | LoadState::NotResident { .. })
                    );
                if !live && (pending || state.is_none()) {
                    return Some((id, !is_runtime_asset_resident(world, id)));
                }
                if pending {
                    return None;
                }
                Some((id, false))
            })
            .collect::<Vec<_>>()
    };
    {
        let live_products = &mut world.resource_mut::<AssetRequests>().live_products;
        live_products.clear();
        if live_products.capacity() > 256 {
            live_products.shrink_to_fit();
        }
    }
    for (id, abandon) in finished {
        let mut server = world.resource_mut::<AssetServer>();
        server.runtime.managed_only.remove(&id);
        if let Some(request) = server.runtime.requests.remove(&id) {
            server.io.release_reservation(request.order);
            server.io.cancel();
        }
        if abandon {
            world.resource_mut::<AssetStates>().abandon_unpublished(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn prune_scans_active_subscribers_linearly_and_skips_when_managed_only_is_empty() {
        const COUNT: usize = 256;
        let mut app = nara_app::App::new();
        app.add_plugin(crate::AssetPlugin).unwrap();
        let world = app.world_mut().unwrap();

        let mut counters = Vec::with_capacity(COUNT);
        let mut handles = Vec::with_capacity(COUNT);
        for index in 1..=COUNT {
            let id: AssetId = format!("0193a100-1111-7000-8000-{index:012x}")
                .parse()
                .unwrap();
            let product = AssetProductRef::primary(id);
            let handle = world
                .resource_mut::<AssetServer>()
                .reserve_product::<Vec<u8>>(product)
                .unwrap();
            world
                .resource_mut::<AssetServer>()
                .runtime
                .managed_only
                .insert(handle.id(), product);
            world
                .resource_mut::<AssetStates>()
                .set_loading(handle.id(), false);

            let counter = Arc::new(AtomicUsize::new(0));
            let is_live = index % 2 == 0;
            let count_ref = Arc::clone(&counter);
            world
                .resource_mut::<AssetRequests>()
                .active
                .push(Subscriber {
                    product,
                    pending: Box::new(move || {
                        count_ref.fetch_add(1, Ordering::Relaxed);
                        is_live
                    }),
                    advance: Box::new(|_| true),
                });
            counters.push(counter);
            handles.push((handle.id(), is_live));
        }

        prune(world);

        let mut total_calls = 0usize;
        for counter in &counters {
            let calls = counter.swap(0, Ordering::Relaxed);
            assert!(
                calls <= 1,
                "subscriber pending predicate called {calls} times in one prune"
            );
            total_calls += calls;
        }
        assert_eq!(total_calls, COUNT);

        let server = world.resource::<AssetServer>();
        let states = world.resource::<AssetStates>();
        for (handle, is_live) in handles {
            assert_eq!(server.runtime.managed_only.contains_key(&handle), is_live);
            if is_live {
                assert_eq!(
                    states.state(handle).unwrap().load_state(),
                    &LoadState::Loading
                );
            } else {
                assert!(states.state(handle).is_none());
            }
        }

        // Fast path: when managed_only is empty, prune must not touch any subscriber predicates.
        world
            .resource_mut::<AssetServer>()
            .runtime
            .managed_only
            .clear();
        prune(world);
        assert!(
            counters
                .iter()
                .all(|counter| counter.load(Ordering::Relaxed) == 0),
            "prune must skip active subscriber scan when managed_only is empty"
        );
    }

    #[test]
    fn prune_clears_and_shrinks_live_products_after_spike() {
        const SPIKE: usize = 300;
        let mut app = nara_app::App::new();
        app.add_plugin(crate::AssetPlugin).unwrap();
        let world = app.world_mut().unwrap();

        for index in 1..=SPIKE {
            let id: AssetId = format!("0193a100-1111-7000-8000-{index:012x}")
                .parse()
                .unwrap();
            let product = AssetProductRef::primary(id);
            let handle = world
                .resource_mut::<AssetServer>()
                .reserve_product::<Vec<u8>>(product)
                .unwrap();
            world
                .resource_mut::<AssetServer>()
                .runtime
                .managed_only
                .insert(handle.id(), product);
            world
                .resource_mut::<AssetStates>()
                .set_loading(handle.id(), false);
            world
                .resource_mut::<AssetRequests>()
                .active
                .push(Subscriber {
                    product,
                    pending: Box::new(|| true),
                    advance: Box::new(|_| true),
                });
        }

        prune(world);

        let live_products = &world.resource::<AssetRequests>().live_products;
        assert!(live_products.is_empty());
        assert!(
            live_products.capacity() <= 256,
            "live_products retained spike capacity {}",
            live_products.capacity()
        );
    }
}
