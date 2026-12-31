use std::{
    cmp::Ordering,
    collections::{HashMap, hash_map::Entry},
    fmt::{self, Debug, Formatter},
    hash::{Hash, Hasher},
    marker::PhantomData,
    num::NonZeroU64,
};

use crate::revision::{RevisionCounter, RevisionIdentity, allocate_revision_id};
use crate::{
    AssetCommit, AssetError, AssetEventKind, AssetEvents, AssetHandleId, AssetIdentityAccess,
    AssetStateError, AssetStateTable, AssetVersion, LoadState,
};

pub trait Asset: Send + Sync + 'static {}

impl<T: Send + Sync + 'static> Asset for T {}

/// A typed runtime identity. The asset store owns the value.
pub struct Handle<T> {
    id: AssetHandleId,
    // Type claims use exact TypeIds, including for function pointers.
    marker: PhantomData<fn(T) -> T>,
}

/// Allocates a typed identity without registering it with an asset server.
pub fn allocate_anonymous_handle<T>() -> Result<Handle<T>, AssetError> {
    AssetHandleId::allocate_anonymous().map(Handle::new)
}

impl<T> Handle<T> {
    pub(crate) const fn new(id: AssetHandleId) -> Self {
        Self {
            id,
            marker: PhantomData,
        }
    }

    #[must_use]
    pub const fn id(self) -> AssetHandleId {
        self.id
    }
}

impl<T> Copy for Handle<T> {}

impl<T> Clone for Handle<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Debug for Handle<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Handle").field(&self.id).finish()
    }
}

impl<T> fmt::Display for Handle<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.id.raw(), formatter)
    }
}

impl<T> PartialEq for Handle<T> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<T> Eq for Handle<T> {}

impl<T> PartialOrd for Handle<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Handle<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.id.cmp(&other.id)
    }
}

impl<T> Hash for Handle<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// Identity of a stored value revision, used by renderer caches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AssetSlotRevision(RevisionIdentity);

impl AssetSlotRevision {
    /// Whether the snapshot captured a value, including snapshots of empty slots.
    #[must_use]
    pub fn is_resident(&self) -> bool {
        self.0.is_resident()
    }

    /// Whether the value has been replaced or mutably accessed in this slot generation.
    #[must_use]
    pub fn was_modified(&self) -> bool {
        self.0.was_modified()
    }

    /// Checks whether both revisions came from the same resident slot generation.
    /// Replacing a value in place keeps its generation until the `u64` revision counter wraps.
    /// Removing and re-inserting the value starts a new generation even if no caller read the
    /// slot while it was empty. An empty slot has no resident generation.
    #[must_use]
    pub fn same_generation(&self, other: &Self) -> bool {
        self.0.is_resident() && self.0.same_generation(&other.0)
    }
}

impl Debug for AssetSlotRevision {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AssetSlotRevision")
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Slot<T> {
    value: T,
    revision: RevisionCounter,
}

/// In-memory values for a single asset type.
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct Assets<T: Asset> {
    values: HashMap<AssetHandleId, Slot<T>>,
    deletions: HashMap<AssetHandleId, NonZeroU64>,
    identity: NonZeroU64,
    changes: RevisionCounter,
    #[cfg(feature = "hot-reload")]
    reload_preview: HashMap<AssetHandleId, T>,
}

impl<T: Asset + Debug> Debug for Assets<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Assets")
            .field("values", &self.values)
            .finish_non_exhaustive()
    }
}

impl<T: Asset> Default for Assets<T> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
            deletions: HashMap::new(),
            identity: allocate_revision_id(),
            changes: RevisionCounter::default(),
            #[cfg(feature = "hot-reload")]
            reload_preview: HashMap::new(),
        }
    }
}

impl<T: Asset> Assets<T> {
    pub fn add(
        &mut self,
        server: &mut impl AssetIdentityAccess,
        value: T,
    ) -> Result<Handle<T>, AssetError> {
        let handle = server.identities_mut().reserve_anonymous()?;
        self.insert(handle, value);
        Ok(handle)
    }

    /// Temporarily expose a candidate during batch validation without publishing a revision.
    #[cfg(feature = "hot-reload")]
    pub fn preview(&mut self, handle: Handle<T>, candidate: T) {
        self.reload_preview.insert(handle.id(), candidate);
    }

    #[cfg(feature = "hot-reload")]
    pub fn end_preview(&mut self, handle: Handle<T>) -> Option<T> {
        self.reload_preview.remove(&handle.id())
    }

    /// Returns the previous value. Retired procedural handles reject the write and return None.
    pub fn insert(&mut self, handle: Handle<T>, value: T) -> Option<T> {
        if !crate::server::is_live(handle.id()) {
            return None;
        }
        self.insert_live(handle, value)
    }

    fn insert_live(&mut self, handle: Handle<T>, value: T) -> Option<T> {
        self.changes.advance();
        match self.values.entry(handle.id()) {
            Entry::Occupied(mut entry) => {
                let slot = entry.get_mut();
                slot.revision.advance();
                Some(std::mem::replace(&mut slot.value, value))
            }
            Entry::Vacant(entry) => {
                self.deletions.remove(&handle.id());
                entry.insert(Slot {
                    value,
                    revision: RevisionCounter::default(),
                });
                None
            }
        }
    }

    /// Stores a loaded value and advances its public version.
    pub fn commit_loaded(
        &mut self,
        handle: Handle<T>,
        value: T,
        states: &mut AssetStateTable<impl Sized>,
        events: &mut AssetEvents,
    ) -> Result<AssetVersion, AssetStateError> {
        let ticket = states.prepare_commit(handle)?;
        let version = ticket.version();
        self.commit_prepared(ticket, value, states, events)?;
        Ok(version)
    }

    /// Publishes a preflighted replacement and gives the caller control over the old value.
    pub fn commit_prepared(
        &mut self,
        ticket: AssetCommit<T>,
        value: T,
        states: &mut AssetStateTable<impl Sized>,
        events: &mut AssetEvents,
    ) -> Result<Option<T>, AssetStateError> {
        states.validate_commit(&ticket)?;
        let handle = ticket.handle();
        let id = handle.id();
        let version = ticket.version();
        let previous = self.insert_live(handle, value);
        let kind = if previous.is_some() {
            AssetEventKind::Modified
        } else {
            AssetEventKind::Added
        };
        states.set_loaded(handle, version, self.slot_revision(handle));
        events.push(id, version, kind);
        Ok(previous)
    }

    /// Records a load error while keeping the last loaded value available.
    pub fn record_reload_failure(
        &mut self,
        handle: Handle<T>,
        states: &mut AssetStateTable<impl Sized>,
        events: &mut AssetEvents,
        message: impl Into<String>,
    ) -> Result<AssetVersion, AssetStateError> {
        let id = handle.id();
        if self.get(handle).is_none() {
            return Err(AssetStateError::UnknownAsset { id });
        }
        states.check_asset_type(handle)?;
        let message = message.into();
        let reported = LoadState::Failed { message };
        let state = states
            .state_mut(id)
            .ok_or(AssetStateError::UnknownAsset { id })?;
        if state.load_state() != &reported {
            state.set_load_state(reported);
        }
        events.push(id, state.version(), AssetEventKind::ReloadFailed);
        Ok(state.version())
    }

    pub fn remove_with_state(
        &mut self,
        handle: Handle<T>,
        states: &mut AssetStateTable<impl Sized>,
        events: &mut AssetEvents,
    ) -> Result<Option<T>, AssetStateError> {
        let ticket = states.prepare_commit(handle)?;
        #[cfg(feature = "runtime")]
        let epoch = AssetStateTable::<()>::reserve_removal_epoch()?;
        states.commit_removal(
            ticket,
            #[cfg(feature = "runtime")]
            epoch,
            events,
        )?;
        Ok(self.remove(handle))
    }

    #[must_use]
    pub fn get(&self, handle: Handle<T>) -> Option<&T> {
        if !crate::server::is_live(handle.id()) {
            return None;
        }
        #[cfg(feature = "hot-reload")]
        if let Some(candidate) = self.reload_preview.get(&handle.id()) {
            return Some(candidate);
        }
        self.values.get(&handle.id()).map(|slot| &slot.value)
    }

    #[must_use]
    pub fn contains_id(&self, id: AssetHandleId) -> bool {
        self.values.contains_key(&id) && crate::server::is_live(id)
    }

    /// Returns whether the handle has a resident value in this store.
    #[must_use]
    pub fn contains(&self, handle: Handle<T>) -> bool {
        self.contains_id(handle.id())
    }

    pub fn get_mut(&mut self, handle: Handle<T>) -> Option<&mut T> {
        if !crate::server::is_live(handle.id()) {
            return None;
        }
        let slot = self.values.get_mut(&handle.id())?;
        self.changes.advance();
        slot.revision.advance();
        Some(&mut slot.value)
    }

    #[cfg(feature = "runtime")]
    pub fn get_mut_loaded(
        &mut self,
        handle: Handle<T>,
        states: &mut AssetStateTable<impl Sized>,
        events: &mut AssetEvents,
    ) -> Result<Option<&mut T>, AssetStateError> {
        let id = handle.id();
        let Some(slot) = self.values.get_mut(&id) else {
            return Ok(None);
        };
        let version = states.prepare_commit(handle)?.version();
        self.changes.advance();
        slot.revision.advance();
        let revision = AssetSlotRevision(RevisionIdentity::capture(
            self.identity,
            Some(&slot.revision),
        ));
        states.set_modified_in_place(handle, version, revision);
        events.push(id, version, AssetEventKind::Modified);
        Ok(Some(&mut slot.value))
    }

    pub fn remove(&mut self, handle: Handle<T>) -> Option<T> {
        let slot = self.values.remove(&handle.id())?;
        self.changes.advance();
        self.deletions.insert(handle.id(), allocate_revision_id());
        Some(slot.value)
    }

    /// Changes on every resident edit, eviction or replacement of this typed store.
    #[must_use]
    pub fn store_revision(&self) -> AssetSlotRevision {
        AssetSlotRevision(RevisionIdentity::capture(
            self.identity,
            Some(&self.changes),
        ))
    }

    /// Permanently releases a server-allocated anonymous handle, including any prior removal
    /// record. Product and path handles are never retired. IDs are never reused.
    pub fn retire(
        &mut self,
        handle: Handle<T>,
        server: &mut impl AssetIdentityAccess,
        states: &mut AssetStateTable<impl Sized>,
        events: &mut AssetEvents,
    ) -> Result<Option<T>, AssetStateError> {
        let id = handle.id();
        let server = server.identities_mut();
        if !server.owns_anonymous(id)
            || server.get_handle::<T>(id).is_none()
            || server.product(id).is_some()
            || server.path(id).is_some()
            || states.state(id).is_some_and(|state| {
                matches!(
                    state.load_state(),
                    LoadState::Loading | LoadState::NotResident { .. }
                )
            })
        {
            return Ok(None);
        }
        states.check_asset_type(handle)?;
        // Dependency edges, requests and leases are keyed exclusively by products.
        let value = if self.contains_id(id) {
            self.remove_with_state(handle, states, events)?
        } else {
            None
        };
        self.deletions.remove(&id);
        server.release_anonymous(id);
        states.forget_retired(id);
        Ok(value)
    }

    /// Returns the latest revision at a slot. Re-insertion creates a fresh revision.
    #[must_use]
    pub fn slot_revision(&self, handle: Handle<T>) -> AssetSlotRevision {
        if let Some(revision) = self.slot_revision_by_id(handle.id()) {
            return revision;
        }
        AssetSlotRevision(match self.deletions.get(&handle.id()) {
            Some(&deletion) => RevisionIdentity::vacant(self.identity, deletion),
            None => RevisionIdentity::capture(self.identity, None),
        })
    }

    /// Returns the latest revision at an existing slot by untyped handle identity.
    #[must_use]
    pub fn slot_revision_by_id(&self, id: AssetHandleId) -> Option<AssetSlotRevision> {
        self.values.get(&id).map(|slot| {
            AssetSlotRevision(RevisionIdentity::capture(
                self.identity,
                Some(&slot.revision),
            ))
        })
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (Handle<T>, &T)> {
        self.values
            .iter()
            .map(|(id, slot)| (Handle::new(*id), &slot.value))
    }

    /// Iterates over resident assets. Each yielded value advances its slot and store revisions.
    pub fn iter_mut(&mut self) -> impl ExactSizeIterator<Item = (Handle<T>, &mut T)> {
        let changes = &mut self.changes;
        self.values.iter_mut().map(move |(id, slot)| {
            changes.advance();
            slot.revision.advance();
            (Handle::new(*id), &mut slot.value)
        })
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &T> {
        self.values.values().map(|slot| &slot.value)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

#[cfg(test)]
#[path = "../tests/unit/asset_slot_revision.rs"]
mod tests;
