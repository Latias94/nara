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
    AssetError, AssetEventKind, AssetEvents, AssetHandleId, AssetServer, AssetStateError,
    AssetStates, AssetVersion, LoadState,
};

pub trait Asset: Send + Sync + 'static {}

impl<T: Send + Sync + 'static> Asset for T {}

/// A typed runtime identity. The asset store owns the value.
pub struct Handle<T> {
    id: AssetHandleId,
    marker: PhantomData<fn() -> T>,
}

/// Allocates a typed identity without registering it with an asset server.
pub fn allocate_anonymous_handle<T>() -> Result<Handle<T>, AssetError> {
    AssetHandleId::allocate().map(Handle::new)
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
    identity: NonZeroU64,
    changes: RevisionCounter,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    pub(crate) reload_preview: HashMap<AssetHandleId, crate::PreparedAsset<T>>,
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
            identity: allocate_revision_id(),
            changes: RevisionCounter::default(),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            reload_preview: HashMap::new(),
        }
    }
}

impl<T: Asset> Assets<T> {
    pub fn add(&mut self, server: &mut AssetServer, value: T) -> Result<Handle<T>, AssetError> {
        let handle = server.reserve_anonymous()?;
        self.insert(handle, value);
        Ok(handle)
    }

    pub fn insert(&mut self, handle: Handle<T>, value: T) -> Option<T> {
        self.changes.advance();
        match self.values.entry(handle.id()) {
            Entry::Occupied(mut entry) => {
                let slot = entry.get_mut();
                slot.revision.advance();
                Some(std::mem::replace(&mut slot.value, value))
            }
            Entry::Vacant(entry) => {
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
        states: &mut AssetStates,
        events: &mut AssetEvents,
    ) -> Result<AssetVersion, AssetStateError> {
        let version = states.next_version(handle.id())?;
        self.commit_loaded_version(handle, value, version, states, events);
        Ok(version)
    }

    /// Commits a preflighted version and gives the caller control over when the old value drops.
    pub(crate) fn commit_loaded_version(
        &mut self,
        handle: Handle<T>,
        value: T,
        version: AssetVersion,
        states: &mut AssetStates,
        events: &mut AssetEvents,
    ) -> Option<T> {
        let id = handle.id();
        let previous = self.insert(handle, value);
        let kind = if previous.is_some() {
            AssetEventKind::Modified
        } else {
            AssetEventKind::Added
        };
        states.set_loaded(id, version, self.slot_revision(handle));
        events.push(id, version, kind);
        previous
    }

    /// Records a load error while keeping the last loaded value available.
    pub fn record_reload_failure(
        &mut self,
        handle: Handle<T>,
        states: &mut AssetStates,
        events: &mut AssetEvents,
        message: impl Into<String>,
    ) -> Result<AssetVersion, AssetStateError> {
        let id = handle.id();
        if self.get(handle).is_none() {
            return Err(AssetStateError::UnknownAsset { id });
        }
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
        states: &mut AssetStates,
        events: &mut AssetEvents,
    ) -> Result<Option<T>, AssetStateError> {
        let id = handle.id();
        let version = states.next_version(id)?;
        states.set_removed(id, version)?;
        let removed = self.remove(handle);
        events.push(id, version, AssetEventKind::Removed);
        Ok(removed)
    }

    #[must_use]
    pub fn get(&self, handle: Handle<T>) -> Option<&T> {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if let Some(candidate) = self.reload_preview.get(&handle.id()) {
            return Some(candidate.value());
        }
        self.values.get(&handle.id()).map(|slot| &slot.value)
    }

    #[must_use]
    pub fn contains_id(&self, id: AssetHandleId) -> bool {
        self.values.contains_key(&id)
    }

    /// Returns whether the handle has a resident value in this store.
    #[must_use]
    pub fn contains(&self, handle: Handle<T>) -> bool {
        self.contains_id(handle.id())
    }

    pub fn get_mut(&mut self, handle: Handle<T>) -> Option<&mut T> {
        let slot = self.values.get_mut(&handle.id())?;
        self.changes.advance();
        slot.revision.advance();
        Some(&mut slot.value)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn get_mut_loaded(
        &mut self,
        handle: Handle<T>,
        states: &mut AssetStates,
        events: &mut AssetEvents,
    ) -> Result<Option<&mut T>, AssetStateError> {
        let id = handle.id();
        let Some(slot) = self.values.get_mut(&id) else {
            return Ok(None);
        };
        let version = states.next_version(id)?;
        self.changes.advance();
        slot.revision.advance();
        let revision = AssetSlotRevision(RevisionIdentity::capture(
            self.identity,
            Some(&slot.revision),
        ));
        states.set_modified_in_place(id, version, revision);
        events.push(id, version, AssetEventKind::Modified);
        Ok(Some(&mut slot.value))
    }

    pub fn remove(&mut self, handle: Handle<T>) -> Option<T> {
        let slot = self.values.remove(&handle.id())?;
        self.changes.advance();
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
        server: &mut AssetServer,
        states: &mut AssetStates,
        events: &mut AssetEvents,
    ) -> Result<Option<T>, AssetStateError> {
        let id = handle.id();
        if server.get_handle::<T>(id).is_none()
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
        // Dependency edges, requests and leases are keyed exclusively by products.
        let value = if self.contains_id(id) {
            self.remove_with_state(handle, states, events)?
        } else {
            None
        };
        server.release_anonymous(id);
        states.forget_retired(id);
        Ok(value)
    }

    /// Returns the latest revision at a slot. Re-insertion creates a fresh revision.
    #[must_use]
    pub fn slot_revision(&self, handle: Handle<T>) -> AssetSlotRevision {
        AssetSlotRevision(RevisionIdentity::capture(
            self.identity,
            self.values.get(&handle.id()).map(|slot| &slot.revision),
        ))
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
