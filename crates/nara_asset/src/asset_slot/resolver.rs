use std::{collections::HashMap, marker::PhantomData, sync::Arc};

use nara_ecs::{Mut, World};

use crate::{
    AssetError, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates, Assets, LoadState,
    NpakEntryKind,
};

use super::{Asset, AssetResolution, AssetResolutionState, AssetSlot, Handle};

/// Resolves a slot through the world asset store. Requests use the server's typed queue and
/// publication state, so all users share the same pending work and last usable version.
pub struct AssetResolver<T: Asset>(PhantomData<fn() -> T>);

impl<T: Asset> AssetResolver<T> {
    /// Reads the current value without creating a load request.
    pub fn resolve<'a>(world: &'a World, slot: Option<&'a AssetSlot<T>>) -> AssetResolution<'a, T> {
        Self::resolve_from(
            slot,
            world.get_resource::<AssetServer>(),
            world.get_resource::<AssetStates>(),
            world.get_resource::<Assets<T>>(),
        )
    }

    /// Reads a slot from resources already borrowed by an ECS system.
    pub fn resolve_from<'a>(
        slot: Option<&'a AssetSlot<T>>,
        server: Option<&AssetServer>,
        states: Option<&AssetStates>,
        assets: Option<&'a Assets<T>>,
    ) -> AssetResolution<'a, T> {
        use AssetResolutionState::{Absent, Failed, Pending, Ready, Stale};

        let handle = match slot {
            None => {
                return AssetResolution {
                    state: Absent,
                    value: None,
                    handle: None,
                };
            }
            Some(AssetSlot::Inline(value)) => {
                return AssetResolution {
                    state: Ready,
                    value: Some(value),
                    handle: None,
                };
            }
            Some(AssetSlot::Handle(handle)) => Some(*handle),
            Some(AssetSlot::Product(reference)) => {
                server.and_then(|server| server.get_product_handle(*reference))
            }
        };
        let status = handle.and_then(|handle| states?.state(handle.id()));
        let value = handle
            .filter(|_| status.is_none_or(|state| state.usable_version().is_some()))
            .and_then(|handle| assets?.get(handle));
        let state = match (status.map(|state| state.load_state()), value.is_some()) {
            (
                Some(LoadState::Failed { .. } | LoadState::Loading | LoadState::NotResident { .. }),
                true,
            ) => Stale,
            (Some(LoadState::Failed { .. }), false) => Failed,
            (_, true) => Ready,
            (Some(LoadState::Loading | LoadState::NotResident { .. }), false) => Pending,
            (None | Some(LoadState::Loaded | LoadState::Removed), false)
                if matches!(slot, Some(AssetSlot::Product(_)))
                    || handle.is_some_and(|handle| {
                        server.is_some_and(|server| server.product(handle.id()).is_some())
                    }) =>
            {
                Pending
            }
            _ => Absent,
        };
        AssetResolution {
            state,
            value,
            handle,
        }
    }

    /// Requests an unresolved product, reusing a pending load or an existing publication.
    pub fn request(
        world: &mut World,
        slot: &AssetSlot<T>,
    ) -> Result<Option<Handle<T>>, AssetError> {
        Self::request_in_world(world, slot, true, false)
    }

    /// Requests the product again after a load error. A failed refresh continues to expose
    /// its previously published value until a new candidate commits.
    pub fn retry(world: &mut World, slot: &AssetSlot<T>) -> Result<Option<Handle<T>>, AssetError> {
        Self::request_in_world(world, slot, true, true)
    }

    /// Requests a slot from a decoded typed link. Kind validation still occurs in the loader.
    pub fn request_linked(
        world: &mut World,
        slot: &AssetSlot<T>,
    ) -> Result<Option<Handle<T>>, AssetError> {
        Self::request_in_world(world, slot, false, false)
    }

    /// Validates every outstanding link before queuing any bytes from the batch. When adopting a
    /// new binding, validate its whole identity, including links with an existing publication.
    pub fn request_linked_batch(
        world: &mut World,
        references: &[AssetProductRef],
        kind: NpakEntryKind,
        validate_all: bool,
    ) -> Result<Vec<Handle<T>>, (AssetProductRef, AssetError)> {
        let Some(&first) = references.first() else {
            return Ok(Vec::new());
        };
        world
            .try_resource_scope(|world: &mut World, mut server: Mut<AssetServer>| {
                let assets = world.get_resource::<Assets<T>>();
                let states = world.get_resource::<AssetStates>();
                let mut requests = Vec::with_capacity(references.len());
                for &reference in references {
                    let status = server.product_request_status(reference, assets, states, false);
                    if validate_all || status.is_err() {
                        server
                            .validate_pending_link::<T>(reference, kind)
                            .map_err(|error| (reference, error))?;
                    }
                    requests.push((reference, status));
                }
                requests
                    .into_iter()
                    .map(|(reference, status)| match status {
                        Ok(handle) => Ok(handle),
                        Err(retry) => server
                            .enqueue_validated_product::<T>(reference, retry)
                            .map_err(|error| (reference, error)),
                    })
                    .collect()
            })
            .unwrap_or(Err((first, AssetError::MissingRuntimeSource)))
    }

    fn request_in_world(
        world: &mut World,
        slot: &AssetSlot<T>,
        check_kind: bool,
        retry: bool,
    ) -> Result<Option<Handle<T>>, AssetError> {
        match slot {
            AssetSlot::Inline(_) => return Ok(None),
            AssetSlot::Handle(handle)
                if world
                    .get_resource::<AssetServer>()
                    .and_then(|server| server.product(handle.id()))
                    .is_none() =>
            {
                return Ok(Some(*handle));
            }
            _ => {}
        }
        world
            .try_resource_scope(|world: &mut World, mut server: Mut<AssetServer>| {
                Self::request_from_resources(
                    slot,
                    &mut server,
                    world.get_resource::<AssetStates>(),
                    world.get_resource::<Assets<T>>(),
                    check_kind,
                    retry,
                )
            })
            .unwrap_or(Err(AssetError::MissingRuntimeSource))
    }

    /// Requests a typed slot using resources already borrowed by an ECS system.
    pub fn request_from(
        slot: &AssetSlot<T>,
        server: &mut AssetServer,
        states: Option<&AssetStates>,
        assets: Option<&Assets<T>>,
        retry_failed: bool,
    ) -> Result<Option<Handle<T>>, AssetError> {
        Self::request_from_resources(slot, server, states, assets, true, retry_failed)
    }

    fn request_from_resources(
        slot: &AssetSlot<T>,
        server: &mut AssetServer,
        states: Option<&AssetStates>,
        assets: Option<&Assets<T>>,
        check_kind: bool,
        retry_failed: bool,
    ) -> Result<Option<Handle<T>>, AssetError> {
        let Some(reference) = Self::product_reference(slot, server) else {
            return Ok(match slot {
                AssetSlot::Handle(handle) => Some(*handle),
                _ => None,
            });
        };
        server
            .request_product(reference, assets, states, check_kind, retry_failed)
            .map(Some)
    }

    /// Finds the source product of a product slot or a product-backed handle.
    pub fn product_reference(
        slot: &AssetSlot<T>,
        server: &AssetServer,
    ) -> Option<crate::AssetProductRef> {
        match slot {
            AssetSlot::Product(reference) => Some(*reference),
            AssetSlot::Handle(handle) => server.product(handle.id()),
            AssetSlot::Inline(_) => None,
        }
    }
}

/// Shares immutable product snapshots between extraction consumers until the slot changes.
pub struct AssetSnapshots<T: Asset>(HashMap<Handle<T>, (AssetSlotRevision, Arc<T>)>);

impl<T: Asset> Default for AssetSnapshots<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T: Asset + Clone> AssetSnapshots<T> {
    pub fn resolve(&mut self, world: &World, slot: &AssetSlot<T>) -> Option<Arc<T>> {
        if let AssetSlot::Inline(asset) = slot {
            return Some(Arc::clone(asset));
        }
        let resolved = AssetResolver::resolve(world, Some(slot));
        let (handle, value) = (resolved.handle?, resolved.value?);
        let revision = world.get_resource::<Assets<T>>()?.slot_revision(handle);
        let entry = self
            .0
            .entry(handle)
            .or_insert_with(|| (revision.clone(), Arc::new(value.clone())));
        if entry.0 != revision {
            *entry = (revision, Arc::new(value.clone()));
        }
        Some(Arc::clone(&entry.1))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn prune(&mut self) {
        self.0.retain(|_, (_, asset)| Arc::strong_count(asset) > 1);
    }
}
