use nara_reflect::Schema;

use super::{
    ManagedBackend, SaveManager, SavePersistence, SaveRequestState, SaveSlotStatus,
    session::SaveView,
};
use crate::{SaveDurability, SaveRevision, SaveSlotKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveReadiness {
    pub pending_slots: usize,
    pub failed_slots: usize,
    pub persistence: SavePersistence,
}

impl SaveReadiness {
    /// All registered slots have settled and accept writes.
    pub fn is_ready(self) -> bool {
        self.pending_slots == 0
            && !self.has_failures()
            && matches!(
                self.persistence,
                SavePersistence::Durable | SavePersistence::SessionOnly
            )
    }

    pub fn has_failures(self) -> bool {
        self.failed_slots != 0
    }
}

/// The published failure and request state at the transition, even after a later retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFailure {
    pub quota_exceeded: bool,
    pub required_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub status: SaveSlotStatus,
    pub request_state: SaveRequestState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveLifecycleEvent {
    Ready(SaveSlotKey),
    Recovered(SaveSlotKey),
    Migrated(SaveSlotKey),
    Committed(SaveSlotKey, SaveRevision),
    Failed(SaveSlotKey, SaveFailure),
}

impl<T> SaveView<T> {
    // Slots can be used indefinitely without an event reader.
    pub(super) fn emit(&mut self, event: SaveLifecycleEvent) {
        const HISTORY: usize = 256;
        if self.events.len() == HISTORY {
            // Preserve the most recent unconsumed failure, even after recovery.
            let protect_front = matches!(self.events.front(), Some(SaveLifecycleEvent::Failed(..)))
                && !matches!(event, SaveLifecycleEvent::Failed(..))
                && !self
                    .events
                    .iter()
                    .skip(1)
                    .any(|item| matches!(item, SaveLifecycleEvent::Failed(..)));
            self.events.remove(usize::from(protect_front));
        }
        self.events.push_back(event);
    }

    pub(super) fn transition(&mut self, key: &SaveSlotKey, status: SaveSlotStatus) {
        if self.status == status && self.last_quota == self.quota {
            return;
        }
        let recovered = matches!(
            self.status,
            SaveSlotStatus::Error(_) | SaveSlotStatus::ReadOnly(_)
        );
        self.last_quota = self.quota;
        self.status = status;
        match &self.status {
            SaveSlotStatus::Ready => {
                if recovered
                    && !matches!(self.events.back(), Some(SaveLifecycleEvent::Recovered(_)))
                {
                    self.emit(SaveLifecycleEvent::Recovered(key.clone()));
                }
                self.emit(SaveLifecycleEvent::Ready(key.clone()));
            }
            SaveSlotStatus::Error(_) | SaveSlotStatus::ReadOnly(_) => {
                self.emit(SaveLifecycleEvent::Failed(
                    key.clone(),
                    SaveFailure {
                        quota_exceeded: self.quota.is_some(),
                        required_bytes: self.quota.and_then(|q| q.0),
                        available_bytes: self.quota.and_then(|q| q.1),
                        status: self.status.clone(),
                        request_state: self.request_state.clone(),
                    },
                ));
            }
            SaveSlotStatus::Loading | SaveSlotStatus::Saving => {}
        }
    }

    fn reject_pending_write(&mut self) {
        let reason = match &self.status {
            SaveSlotStatus::ReadOnly(message) | SaveSlotStatus::Error(message) => message.clone(),
            _ => crate::SaveError::PermissionDenied.to_string(),
        };
        self.request_state = SaveRequestState::Rejected(reason);
    }

    /// Move worker notifications once, sharing the verified snapshot without cloning T.
    pub(super) fn publish(&mut self, key: &SaveSlotKey, worker: &mut Self, reject_queued: bool) {
        if reject_queued {
            worker.reject_pending_write();
        }
        self.request_state.clone_from(&worker.request_state);
        self.snapshot.clone_from(&worker.snapshot);
        self.receipt = worker.receipt;
        self.revision = worker.revision;
        self.import.clone_from(&worker.import);
        self.reload_generation = worker.reload_generation;
        self.capabilities = worker.capabilities;
        self.quota = worker.quota;
        for event in worker.events.drain(..) {
            self.emit(event);
        }
        self.transition(key, worker.status.clone());
    }
}

impl<T: Schema, B: ManagedBackend> super::ManagedSaveSlot<T, B> {
    /// Includes read-only background refreshes and checkpoints waiting behind them.
    pub(super) fn is_busy(&self) -> bool {
        self.has_active_task()
            || self.has_pending_write()
            || matches!(
                self.status(),
                SaveSlotStatus::Loading | SaveSlotStatus::Saving
            )
    }

    /// Consume notifications even after removal or replacement in a manager.
    pub fn drain_events(&mut self) -> impl Iterator<Item = SaveLifecycleEvent> + '_ {
        std::iter::from_fn(|| self.view.events.pop_front())
    }
}

impl<T: Schema, B: ManagedBackend> SaveManager<T, B> {
    /// Reports the weakest guarantee. A writable backend with unknown retention can
    /// only guarantee the current session. An empty manager has no available storage.
    pub fn readiness(&self) -> SaveReadiness {
        let mut result = SaveReadiness {
            pending_slots: 0,
            failed_slots: 0,
            persistence: if self.slots.is_empty() {
                SavePersistence::Unavailable
            } else {
                SavePersistence::Durable
            },
        };
        for slot in self.slots.values() {
            result.pending_slots += usize::from(slot.is_busy());
            match slot.status() {
                SaveSlotStatus::Loading | SaveSlotStatus::Saving => {}
                SaveSlotStatus::Error(_) => {
                    result.failed_slots += 1;
                    result.persistence = SavePersistence::Unavailable;
                    continue;
                }
                SaveSlotStatus::ReadOnly(_) => {
                    result.failed_slots += 1;
                    if result.persistence != SavePersistence::Unavailable {
                        result.persistence = SavePersistence::ReadOnly;
                    }
                    continue;
                }
                SaveSlotStatus::Ready => {}
            }
            match slot.view.capabilities {
                None => result.persistence = SavePersistence::Unavailable,
                Some(caps)
                    if result.persistence == SavePersistence::Durable
                        && (caps.durability == SaveDurability::Volatile
                            || !matches!(
                                caps.cross_session_persistence,
                                SavePersistence::Persistent | SavePersistence::Durable
                            )) =>
                {
                    result.persistence = SavePersistence::SessionOnly;
                }
                _ => {}
            }
        }
        result
    }

    /// Drains up to 256 transitions per active slot (including the latest failure), in slot-name then publication order.
    pub fn drain_events(&mut self) -> impl Iterator<Item = SaveLifecycleEvent> + '_ {
        self.slots
            .values_mut()
            .flat_map(super::ManagedSaveSlot::drain_events)
    }
}
