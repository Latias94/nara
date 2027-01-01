use std::{
    any::TypeId,
    collections::{HashMap, VecDeque},
    fmt::{self, Display, Formatter},
    num::NonZeroU64,
};

#[cfg(feature = "runtime")]
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{AssetHandleId, AssetSlotRevision, Handle, revision::allocate_revision_id};

// Requests and explicit removals can be made through disjoint ECS resources.
#[cfg(feature = "runtime")]
static REMOVAL_EPOCH: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AssetVersion(u64);

impl AssetVersion {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl Display for AssetVersion {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    /// Decoding can resume after this product becomes resident in the mounted build.
    NotResident {
        reference: crate::AssetProductRef,
    },
    Loaded,
    Failed {
        message: String,
    },
    Removed,
}

impl LoadState {
    /// The exact product whose source bytes were missing during the last decode.
    #[must_use]
    pub const fn deferred_product(&self) -> Option<crate::AssetProductRef> {
        match self {
            Self::NotResident { reference } => Some(*reference),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetState {
    version: AssetVersion,
    asset_type: Option<TypeId>,
    // The latest attempt can fail or defer independently of the last publication.
    load_state: LoadState,
    published_slot: Option<AssetSlotRevision>,
    #[cfg(feature = "runtime")]
    published_source_generation: u64,
    dependencies: Vec<crate::AssetProductRef>,
    #[cfg(feature = "runtime")]
    removed_at: u64,
}

impl AssetState {
    #[must_use]
    pub const fn version(&self) -> AssetVersion {
        self.version
    }

    #[cfg(feature = "runtime")]
    #[must_use]
    pub const fn published_source_generation(&self) -> u64 {
        self.published_source_generation
    }

    /// Returns the last usable version, including after a failed refresh.
    #[must_use]
    pub const fn usable_version(&self) -> Option<AssetVersion> {
        if self.published_slot.is_some() {
            Some(self.version)
        } else {
            None
        }
    }

    /// A publication is usable only while its exact typed slot still exists.
    #[must_use]
    pub fn published_value(&self, actual: Option<AssetSlotRevision>) -> Option<AssetVersion> {
        (self.published_slot? == actual?).then_some(self.version)
    }

    /// Returns the usable version when the publication belongs to this asset type.
    #[must_use]
    pub fn usable_version_for<T: 'static>(&self) -> Option<AssetVersion> {
        (self.asset_type == Some(TypeId::of::<T>()))
            .then(|| self.usable_version())
            .flatten()
    }

    /// Returns the published version when the publication belongs to `T` and matches its exact slot.
    #[must_use]
    pub fn published_value_for<T: 'static>(
        &self,
        actual: Option<AssetSlotRevision>,
    ) -> Option<AssetVersion> {
        (self.asset_type == Some(TypeId::of::<T>()))
            .then(|| self.published_value(actual))
            .flatten()
    }

    #[must_use]
    pub const fn load_state(&self) -> &LoadState {
        &self.load_state
    }

    /// The product holding up the active candidate, including during a stale refresh.
    #[must_use]
    pub const fn deferred_product(&self) -> Option<crate::AssetProductRef> {
        self.load_state.deferred_product()
    }

    /// Exact product dependencies recorded for the usable version.
    #[must_use]
    pub fn dependencies(&self) -> &[crate::AssetProductRef] {
        &self.dependencies
    }

    pub(crate) fn set_load_state(&mut self, load_state: LoadState) {
        self.load_state = load_state;
    }

    #[cfg(feature = "runtime")]
    fn clear_publication(&mut self) {
        self.published_slot = None;
        self.dependencies.clear();
    }
}

/// A reserved version for one typed handle in one publication table.
/// Committing consumes the ticket and checks that the previous version still matches.
pub struct AssetCommit<T> {
    table: NonZeroU64,
    #[cfg(feature = "runtime")]
    source_generation: u64,
    handle: Handle<T>,
    previous: Option<AssetVersion>,
    version: AssetVersion,
}

impl<T> AssetCommit<T> {
    pub const fn handle(&self) -> Handle<T> {
        self.handle
    }

    pub const fn version(&self) -> AssetVersion {
        self.version
    }
}

/// A removal boundary shared by all removals in one batch.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy)]
pub struct AssetRemovalEpoch(u64);

pub type AssetStates = AssetStateTable<crate::AssetError>;

#[derive(Debug)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
#[cfg_attr(feature = "runtime", component(on_add = crate::AssetWorldView::register_states::<Self>))]
pub struct AssetStateTable<E> {
    identity: NonZeroU64,
    states: HashMap<AssetHandleId, AssetState>,
    #[cfg(feature = "runtime")]
    stores: HashMap<TypeId, ReadSlot>,
    #[cfg(feature = "runtime")]
    source_generation: u64,
    #[cfg(feature = "runtime")]
    failures: HashMap<AssetHandleId, std::sync::Arc<E>>,
    #[cfg(not(feature = "runtime"))]
    error_type: std::marker::PhantomData<fn() -> E>,
}

impl<E> Default for AssetStateTable<E> {
    fn default() -> Self {
        Self {
            identity: allocate_revision_id(),
            states: HashMap::new(),
            #[cfg(feature = "runtime")]
            stores: HashMap::new(),
            #[cfg(feature = "runtime")]
            source_generation: 0,
            #[cfg(feature = "runtime")]
            failures: HashMap::new(),
            #[cfg(not(feature = "runtime"))]
            error_type: std::marker::PhantomData,
        }
    }
}

#[cfg(feature = "runtime")]
type ReadSlot = fn(&nara_ecs::World, AssetHandleId) -> Option<AssetSlotRevision>;

impl<E> AssetStateTable<E> {
    /// Includes procedural stores that have no runtime loader.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub fn published_version_in(
        &self,
        world: &nara_ecs::World,
        id: AssetHandleId,
    ) -> Option<AssetVersion> {
        let state = self.state(id)?;
        let read = self.stores.get(&state.asset_type?)?;
        state.published_value(read(world, id))
    }

    #[cfg(feature = "runtime")]
    pub fn record_load_error(&mut self, id: AssetHandleId, error: E) {
        self.failures.insert(id, std::sync::Arc::new(error));
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn state(&self, id: AssetHandleId) -> Option<&AssetState> {
        self.states.get(&id)
    }

    #[must_use]
    pub fn version(&self, id: AssetHandleId) -> Option<AssetVersion> {
        self.state(id).map(AssetState::version)
    }

    /// Returns the version eligible for a load when the typed store has no resident value.
    /// A value inserted directly into the store can be evicted before any load record exists.
    #[must_use]
    pub fn missing_asset_load_version(&self, id: AssetHandleId) -> Option<AssetVersion> {
        match self.state(id) {
            None => Some(AssetVersion::ZERO),
            Some(state) => match state.load_state() {
                LoadState::Loaded | LoadState::Removed | LoadState::NotResident { .. } => {
                    Some(state.version())
                }
                LoadState::Failed { .. } if state.published_slot.is_some() => Some(state.version()),
                LoadState::Loading | LoadState::Failed { .. } => None,
            },
        }
    }

    #[must_use]
    pub fn published_slot_revision(&self, id: AssetHandleId) -> Option<&AssetSlotRevision> {
        self.state(id)?.published_slot.as_ref()
    }

    /// Structured failure from the latest frame-driven load, until retry or removal.
    #[cfg(feature = "runtime")]
    pub fn load_error(&self, id: AssetHandleId) -> Option<std::sync::Arc<E>> {
        self.failures.get(&id).cloned()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (AssetHandleId, &AssetState)> {
        self.states.iter().map(|(id, state)| (*id, state))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.states.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub(crate) fn forget_retired(&mut self, id: AssetHandleId) {
        #[cfg(feature = "runtime")]
        self.failures.remove(&id);
        self.states.remove(&id);
    }

    pub fn next_version(&self, id: AssetHandleId) -> Result<AssetVersion, AssetStateError> {
        let current = self.version(id).unwrap_or(AssetVersion::ZERO);
        current
            .0
            .checked_add(1)
            .map(AssetVersion)
            .ok_or(AssetStateError::VersionExhausted { id, current })
    }

    /// Checks that the version can advance before a caller stages a publication.
    pub fn prepare_commit<T: 'static>(
        &self,
        handle: Handle<T>,
    ) -> Result<AssetCommit<T>, AssetStateError> {
        self.check_asset_type(handle)?;
        let id = handle.id();
        if !crate::server::is_live(id) {
            return Err(AssetStateError::UnknownAsset { id });
        }
        Ok(AssetCommit {
            table: self.identity,
            #[cfg(feature = "runtime")]
            source_generation: self.source_generation,
            handle,
            previous: self.version(id),
            version: self.next_version(id)?,
        })
    }

    pub fn validate_commit<T>(&self, ticket: &AssetCommit<T>) -> Result<(), AssetStateError> {
        let id = ticket.handle.id();
        #[cfg(feature = "runtime")]
        if ticket.source_generation != self.source_generation {
            return Err(AssetStateError::StaleCommit { id });
        }
        if ticket.table != self.identity
            || ticket.previous != self.version(id)
            || !crate::server::is_live(id)
        {
            return Err(AssetStateError::StaleCommit { id });
        }
        Ok(())
    }

    pub(crate) fn check_asset_type<T: 'static>(
        &self,
        handle: Handle<T>,
    ) -> Result<(), AssetStateError> {
        let id = handle.id();
        if self
            .state(id)
            .and_then(|state| state.asset_type)
            .is_some_and(|asset_type| asset_type != TypeId::of::<T>())
        {
            return Err(AssetStateError::TypeMismatch { id });
        }
        Ok(())
    }

    pub(crate) fn state_mut(&mut self, id: AssetHandleId) -> Option<&mut AssetState> {
        self.states.get_mut(&id)
    }

    #[cfg(feature = "hot-reload")]
    pub fn finish_unchanged_reload(&mut self, id: AssetHandleId) {
        if let Some(state) = self.state_mut(id) {
            state.set_load_state(LoadState::Loaded);
        }
    }

    #[cfg(feature = "runtime")]
    pub fn removal_epoch() -> u64 {
        REMOVAL_EPOCH.load(Ordering::Relaxed)
    }

    #[cfg(feature = "runtime")]
    pub fn request_is_current(&self, id: AssetHandleId, requested_at: u64) -> bool {
        self.state(id)
            .is_none_or(|state| state.removed_at <= requested_at)
    }

    #[cfg(feature = "runtime")]
    pub fn set_loading(&mut self, id: AssetHandleId, resident: bool) {
        self.failures.remove(&id);
        let state = self.states.entry(id).or_insert_with(|| AssetState {
            version: AssetVersion::ZERO,
            asset_type: None,
            load_state: LoadState::Loading,
            published_slot: None,
            published_source_generation: 0,
            dependencies: Vec::new(),
            removed_at: 0,
        });
        if !resident {
            state.clear_publication();
        }
        state.set_load_state(LoadState::Loading);
    }

    #[cfg(feature = "runtime")]
    pub fn set_dependencies(
        &mut self,
        id: AssetHandleId,
        dependencies: Vec<crate::AssetProductRef>,
    ) {
        if let Some(state) = self.state_mut(id) {
            state.dependencies = dependencies;
        }
    }

    #[cfg(feature = "runtime")]
    pub fn abandon_unpublished(&mut self, id: AssetHandleId) {
        if let Some(state) = self.states.get_mut(&id) {
            state.clear_publication();
            state.set_load_state(LoadState::Removed);
            if state.version == AssetVersion::ZERO && state.removed_at == 0 {
                self.states.remove(&id);
            }
        }
    }

    #[cfg(feature = "runtime")]
    pub fn reset_source_outcomes(
        &mut self,
        generation: u64,
        mut revision: impl FnMut(AssetHandleId) -> Option<AssetSlotRevision>,
    ) -> Vec<AssetHandleId> {
        self.failures.clear();
        self.source_generation = generation;
        let mut deferred = Vec::new();
        for (&id, state) in &mut self.states {
            if state.deferred_product().is_some() {
                deferred.push(id);
                state.set_load_state(LoadState::Loading);
                continue;
            }
            if matches!(state.load_state, LoadState::Failed { .. })
                && state.published_value(revision(id)).is_none()
            {
                state.clear_publication();
                state.set_load_state(LoadState::Removed);
            }
        }
        deferred
    }

    #[cfg(feature = "runtime")]
    pub fn fail_loading(&mut self, id: AssetHandleId, message: String, events: &mut AssetEvents) {
        self.failures.remove(&id);
        if let Some(state) = self.state_mut(id) {
            state.set_load_state(LoadState::Failed { message });
            let kind = if state.published_slot.is_some() {
                AssetEventKind::ReloadFailed
            } else {
                AssetEventKind::LoadFailed
            };
            events.push(id, state.version(), kind);
        }
    }

    #[cfg(feature = "runtime")]
    pub fn defer_loading(&mut self, id: AssetHandleId, reference: crate::AssetProductRef) {
        if let Some(state) = self.state_mut(id) {
            state.set_load_state(LoadState::NotResident { reference });
        }
    }

    #[cfg(feature = "runtime")]
    fn register_store<T: crate::Asset>(&mut self) {
        self.stores.entry(TypeId::of::<T>()).or_insert(|world, id| {
            let assets = world.get_resource::<crate::Assets<T>>()?;
            assets
                .contains_id(id)
                .then(|| assets.slot_revision(Handle::new(id)))
        });
    }

    pub(crate) fn set_loaded<T: crate::Asset>(
        &mut self,
        handle: Handle<T>,
        version: AssetVersion,
        slot: AssetSlotRevision,
    ) {
        let id = handle.id();
        #[cfg(feature = "runtime")]
        let removed_at = self.state(id).map_or(0, |state| state.removed_at);
        #[cfg(feature = "runtime")]
        self.register_store::<T>();
        #[cfg(feature = "runtime")]
        self.failures.remove(&id);
        self.states.insert(
            id,
            AssetState {
                version,
                asset_type: Some(TypeId::of::<T>()),
                load_state: LoadState::Loaded,
                published_slot: Some(slot),
                #[cfg(feature = "runtime")]
                published_source_generation: self.source_generation,
                dependencies: Vec::new(),
                #[cfg(feature = "runtime")]
                removed_at,
            },
        );
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn set_modified_in_place<T: crate::Asset>(
        &mut self,
        handle: Handle<T>,
        version: AssetVersion,
        slot: AssetSlotRevision,
    ) {
        let id = handle.id();
        self.register_store::<T>();
        self.failures.remove(&id);
        if let Some(state) = self.state_mut(id) {
            state.version = version;
            state.asset_type = Some(TypeId::of::<T>());
            state.load_state = LoadState::Loaded;
            state.published_slot = Some(slot);
        } else {
            self.set_loaded(handle, version, slot);
        }
    }

    #[cfg(feature = "runtime")]
    pub fn reserve_removal_epoch() -> Result<AssetRemovalEpoch, AssetStateError> {
        REMOVAL_EPOCH
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |epoch| {
                epoch.checked_add(1)
            })
            .map(|epoch| AssetRemovalEpoch(epoch + 1))
            .map_err(|_| AssetStateError::RemovalEpochExhausted)
    }

    /// Records a removal at a checked version, even if no typed value is resident.
    pub fn commit_removal<T: 'static>(
        &mut self,
        ticket: AssetCommit<T>,
        #[cfg(feature = "runtime")] epoch: AssetRemovalEpoch,
        events: &mut AssetEvents,
    ) -> Result<(), AssetStateError> {
        self.validate_commit(&ticket)?;
        let id = ticket.handle.id();
        let version = ticket.version;
        #[cfg(feature = "runtime")]
        self.failures.remove(&id);
        self.states.insert(
            id,
            AssetState {
                version,
                asset_type: Some(TypeId::of::<T>()),
                load_state: LoadState::Removed,
                published_slot: None,
                #[cfg(feature = "runtime")]
                published_source_generation: 0,
                dependencies: Vec::new(),
                #[cfg(feature = "runtime")]
                removed_at: epoch.0,
            },
        );
        events.push(id, version, AssetEventKind::Removed);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssetStateError {
    #[error("missing asset publication resource {resource}")]
    MissingResource { resource: &'static str },
    #[error("asset {id:?} changed since publication was staged")]
    StaleCommit { id: AssetHandleId },
    #[error("asset {id:?} has a publication for another asset type")]
    TypeMismatch { id: AssetHandleId },
    #[error("asset {id:?} has no loaded state")]
    UnknownAsset { id: AssetHandleId },
    #[error("asset {id:?} version cannot advance past {current}")]
    VersionExhausted {
        id: AssetHandleId,
        current: AssetVersion,
    },
    #[cfg(feature = "runtime")]
    #[error("runtime asset removal epoch exhausted")]
    RemovalEpochExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetEventKind {
    Added,
    Modified,
    Removed,
    LoadFailed,
    ReloadFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetEvent {
    id: AssetHandleId,
    version: AssetVersion,
    kind: AssetEventKind,
}

impl AssetEvent {
    #[must_use]
    pub const fn new(id: AssetHandleId, version: AssetVersion, kind: AssetEventKind) -> Self {
        Self { id, version, kind }
    }

    #[must_use]
    pub const fn id(self) -> AssetHandleId {
        self.id
    }

    #[must_use]
    pub const fn version(self) -> AssetVersion {
        self.version
    }

    #[must_use]
    pub const fn kind(self) -> AssetEventKind {
        self.kind
    }
}

const MAX_ASSET_EVENTS: usize = 4_096;

/// Recent asset changes in publication order. The oldest event expires when the queue fills.
#[derive(Debug, Default)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct AssetEvents {
    events: VecDeque<AssetEvent>,
    sequence: u64,
    latest_reload: Option<(u64, AssetEvent)>,
}

impl AssetEvents {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, id: AssetHandleId, version: AssetVersion, kind: AssetEventKind) {
        if self.events.len() == MAX_ASSET_EVENTS {
            self.events.pop_front();
        }
        let event = AssetEvent::new(id, version, kind);
        self.sequence = self.sequence.saturating_add(1);
        if matches!(
            kind,
            AssetEventKind::Modified | AssetEventKind::ReloadFailed
        ) {
            self.latest_reload = Some((self.sequence, event));
        }
        self.events.push_back(event);
    }

    /// Returns the cursor for the most recent publication, including drained events.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the most recent modification or failed reload and its publication cursor.
    #[must_use]
    pub const fn latest_reload(&self) -> Option<(u64, AssetEvent)> {
        self.latest_reload
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &AssetEvent> {
        self.events.iter()
    }

    /// Tests new events and advances a consumer cursor. A drained or truncated interval
    /// conservatively reports a change so readers can reconcile from resident slots.
    pub fn any_since(
        &self,
        cursor: &mut u64,
        mut matches: impl FnMut(AssetHandleId) -> bool,
    ) -> bool {
        let previous = std::mem::replace(cursor, self.sequence);
        // Saturation loses the distance between publications, just like a drained interval.
        if self.sequence == u64::MAX {
            return true;
        }
        let Some(count) = self.sequence.checked_sub(previous) else {
            return true;
        };
        count > self.events.len() as u64
            || self
                .events
                .iter()
                .rev()
                .take(count as usize)
                .any(|event| matches(event.id()))
    }

    pub fn drain(&mut self) -> Vec<AssetEvent> {
        self.events.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Assets, allocate_anonymous_handle};

    #[test]
    fn saturated_event_cursor_requires_reconciliation_even_after_drain() {
        let mut events = AssetEvents {
            sequence: u64::MAX - 1,
            ..Default::default()
        };
        let handle = allocate_anonymous_handle::<u8>().unwrap();
        let mut cursor = events.sequence();
        for _ in 0..2 {
            events.push(handle.id(), AssetVersion::ZERO, AssetEventKind::Modified);
            events.drain();
            assert!(events.any_since(&mut cursor, |_| false));
        }
    }

    #[test]
    fn tickets_cannot_overwrite_a_newer_value_or_publish_to_another_table() {
        let mut states = AssetStates::new();
        let mut other = AssetStates::new();
        let mut assets = Assets::default();
        let mut events = AssetEvents::new();
        let handle = allocate_anonymous_handle().unwrap();
        let stale = states.prepare_commit(handle).unwrap();
        let misplaced = states.prepare_commit(handle).unwrap();
        let version = assets
            .commit_loaded(handle, 1_u8, &mut states, &mut events)
            .unwrap();
        for (states, ticket) in [(&mut states, stale), (&mut other, misplaced)] {
            assert_eq!(
                assets.commit_prepared(ticket, 2, states, &mut events),
                Err(AssetStateError::StaleCommit { id: handle.id() })
            );
        }
        assert_eq!(assets.get(handle), Some(&1));
        assert_eq!(states.version(handle.id()), Some(version));
        assert!(other.is_empty());
        assert_eq!(events.iter().len(), 1);
    }

    #[test]
    fn divergent_catalogue_claims_cannot_change_another_types_publication() {
        let mut server = crate::AssetServer::new();
        let id = server
            .reserve_path_id(crate::AssetSourcePath::new("value.bin").unwrap())
            .unwrap();
        let bytes = server.clone().claim::<u8>(id).unwrap();
        let words = server.claim::<u16>(id).unwrap();
        let mut states = AssetStates::new();
        let mut events = AssetEvents::new();
        let mut assets = Assets::default();
        let mut other = Assets::default();
        let version = assets
            .commit_loaded(bytes, 1, &mut states, &mut events)
            .unwrap();
        assert_eq!(
            other.commit_loaded(words, 2, &mut states, &mut events),
            Err(AssetStateError::TypeMismatch { id })
        );
        assert_eq!(
            states.state(id).unwrap().usable_version_for::<u8>(),
            Some(version)
        );
        assert!(other.get(words).is_none());
        assert_eq!(events.iter().len(), 1);
    }

    #[test]
    fn exhausted_versions_are_rejected_during_preflight() {
        let mut states = AssetStates::new();
        let handle = allocate_anonymous_handle::<u8>().unwrap();
        let current = AssetVersion::from_raw(u64::MAX);
        let assets = Assets::default();
        states.set_loaded(handle, current, assets.slot_revision(handle));
        assert!(
            matches!(states.prepare_commit(handle), Err(AssetStateError::VersionExhausted { id, current: version }) if id == handle.id() && version == current)
        );
    }
}
