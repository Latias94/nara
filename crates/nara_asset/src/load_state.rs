use std::{
    collections::{HashMap, VecDeque},
    fmt::{self, Display, Formatter},
};

#[cfg(feature = "runtime")]
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{AssetHandleId, AssetSlotRevision};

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
    // The latest attempt can fail or defer independently of the last publication.
    load_state: LoadState,
    published_slot: Option<AssetSlotRevision>,
    #[cfg(feature = "runtime")]
    pub(crate) published_source_generation: u64,
    dependencies: Vec<crate::AssetProductRef>,
    #[cfg(feature = "runtime")]
    removed_at: u64,
}

impl AssetState {
    #[must_use]
    pub const fn version(&self) -> AssetVersion {
        self.version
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

#[derive(Debug, Default)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct AssetStates {
    states: HashMap<AssetHandleId, AssetState>,
    #[cfg(feature = "runtime")]
    source_generation: u64,
    #[cfg(feature = "runtime")]
    pub(crate) failures: HashMap<AssetHandleId, std::sync::Arc<crate::AssetLoadError>>,
}

impl AssetStates {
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
    pub fn load_error(&self, id: AssetHandleId) -> Option<std::sync::Arc<crate::AssetLoadError>> {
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

    pub(crate) fn next_version(&self, id: AssetHandleId) -> Result<AssetVersion, AssetStateError> {
        let current = self.version(id).unwrap_or(AssetVersion::ZERO);
        current
            .0
            .checked_add(1)
            .map(AssetVersion)
            .ok_or(AssetStateError::VersionExhausted { id, current })
    }

    pub(crate) fn state_mut(&mut self, id: AssetHandleId) -> Option<&mut AssetState> {
        self.states.get_mut(&id)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn removal_epoch() -> u64 {
        REMOVAL_EPOCH.load(Ordering::Relaxed)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn request_is_current(&self, id: AssetHandleId, requested_at: u64) -> bool {
        self.state(id)
            .is_none_or(|state| state.removed_at <= requested_at)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn set_loading(&mut self, id: AssetHandleId, resident: bool) {
        self.failures.remove(&id);
        let state = self.states.entry(id).or_insert_with(|| AssetState {
            version: AssetVersion::ZERO,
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
    pub(crate) fn set_dependencies(
        &mut self,
        id: AssetHandleId,
        dependencies: Vec<crate::AssetProductRef>,
    ) {
        if let Some(state) = self.state_mut(id) {
            state.dependencies = dependencies;
        }
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn reset_source_outcomes(
        &mut self,
        generation: u64,
        mut is_resident: impl FnMut(AssetHandleId) -> bool,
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
                && (state.published_slot.is_none() || !is_resident(id))
            {
                state.clear_publication();
                state.set_load_state(LoadState::Removed);
            }
        }
        deferred
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn fail_loading(
        &mut self,
        id: AssetHandleId,
        message: String,
        events: &mut AssetEvents,
    ) {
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
    pub(crate) fn defer_loading(&mut self, id: AssetHandleId, reference: crate::AssetProductRef) {
        if let Some(state) = self.state_mut(id) {
            state.set_load_state(LoadState::NotResident { reference });
        }
    }

    pub(crate) fn set_loaded(
        &mut self,
        id: AssetHandleId,
        version: AssetVersion,
        slot: AssetSlotRevision,
    ) {
        #[cfg(feature = "runtime")]
        let removed_at = self.state(id).map_or(0, |state| state.removed_at);
        #[cfg(feature = "runtime")]
        self.failures.remove(&id);
        self.states.insert(
            id,
            AssetState {
                version,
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
    pub(crate) fn set_modified_in_place(
        &mut self,
        id: AssetHandleId,
        version: AssetVersion,
        slot: AssetSlotRevision,
    ) {
        self.failures.remove(&id);
        if let Some(state) = self.state_mut(id) {
            state.version = version;
            state.load_state = LoadState::Loaded;
            state.published_slot = Some(slot);
        } else {
            self.set_loaded(id, version, slot);
        }
    }

    pub(crate) fn set_removed(
        &mut self,
        id: AssetHandleId,
        version: AssetVersion,
    ) -> Result<(), AssetStateError> {
        #[cfg(feature = "runtime")]
        let removed_at = Self::reserve_removal_epoch()?;
        self.commit_removal(
            id,
            version,
            #[cfg(feature = "runtime")]
            removed_at,
        );
        Ok(())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn reserve_removal_epoch() -> Result<u64, AssetStateError> {
        REMOVAL_EPOCH
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |epoch| {
                epoch.checked_add(1)
            })
            .map(|epoch| epoch + 1)
            .map_err(|_| AssetStateError::RemovalEpochExhausted)
    }

    pub(crate) fn commit_removal(
        &mut self,
        id: AssetHandleId,
        version: AssetVersion,
        #[cfg(feature = "runtime")] removed_at: u64,
    ) {
        #[cfg(feature = "runtime")]
        self.failures.remove(&id);
        self.states.insert(
            id,
            AssetState {
                version,
                load_state: LoadState::Removed,
                published_slot: None,
                #[cfg(feature = "runtime")]
                published_source_generation: 0,
                dependencies: Vec::new(),
                #[cfg(feature = "runtime")]
                removed_at,
            },
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssetStateError {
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

    pub(crate) fn push(&mut self, id: AssetHandleId, version: AssetVersion, kind: AssetEventKind) {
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
