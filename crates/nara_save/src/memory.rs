use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use super::{
    LoadedSaveSlot, SaveBackend, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest,
    SaveDurability, SaveError, SaveFuture, SaveOperationId, SavePersistence, SaveSlotKey,
    SaveSlotRecord,
};

/// A fault to inject into the next memory commit.
#[derive(Debug, Clone, Copy)]
pub enum MemorySaveFault {
    Abort,
    QuotaExceeded,
    PermissionDenied,
    Blocked,
    VersionChange,
    Indeterminate,
    LoseReceiptAfterCommit,
}

/// In-memory transactional storage. Clones address the same storage incarnation.
#[derive(Debug, Clone, Default)]
pub struct MemorySaveBackend {
    limits: crate::SaveLimits,
    state: Arc<Mutex<MemoryState>>,
}

#[derive(Debug, Default)]
struct MemoryState {
    incarnation: u64,
    slots: BTreeMap<SaveSlotKey, Option<SaveSlotRecord>>,
    fault: Option<MemorySaveFault>,
}

impl MemorySaveBackend {
    pub fn fail_next_commit(&self, fault: MemorySaveFault) -> Result<(), SaveError> {
        self.state.lock().map_err(|_| SaveError::Aborted)?.fault = Some(fault);
        Ok(())
    }

    /// Simulates clearing storage and recreating it with a different incarnation.
    pub fn wipe(&self) -> Result<(), SaveError> {
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        state.incarnation = state
            .incarnation
            .checked_add(1)
            .ok_or(SaveError::RevisionExhausted)?;
        state.slots.clear();
        state.fault = None;
        Ok(())
    }
}

impl SaveBackend for MemorySaveBackend {
    fn set_limits(&mut self, limits: crate::SaveLimits) {
        self.limits = limits.bounded();
    }
    fn backend_name(&self) -> &'static str {
        "memory"
    }

    fn capabilities(&self) -> SaveCapabilities {
        SaveCapabilities {
            writable: true,
            durability: SaveDurability::Volatile,
            cross_session_persistence: SavePersistence::Ephemeral,
        }
    }

    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        Box::pin(async move {
            let state = self.state.lock().map_err(|_| SaveError::Aborted)?;
            let capabilities = self.capabilities();
            Ok(Some(match state.slots.get(key).and_then(Option::as_ref) {
                Some(record) => {
                    record.check_size(self.limits, key.location())?;
                    record
                        .clone()
                        .into_loaded(capabilities, key.location())
                        .with_limits(self.limits)
                }
                None => LoadedSaveSlot::empty(state.incarnation, capabilities, key.location()),
            }))
        })
    }

    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        Box::pin(async move {
            let operation_id = request.operation_id;
            let prepared = request.prepare_for(self.limits)?;
            let key = prepared.key().clone();
            let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
            let fault = state.fault.take();
            match fault {
                Some(MemorySaveFault::Abort) => return Err(SaveError::Aborted),
                Some(MemorySaveFault::QuotaExceeded) => return Err(SaveError::QuotaExceeded),
                Some(MemorySaveFault::PermissionDenied) => return Err(SaveError::PermissionDenied),
                Some(MemorySaveFault::Blocked) => return Err(SaveError::Blocked),
                Some(MemorySaveFault::VersionChange) => return Err(SaveError::VersionChange),
                Some(MemorySaveFault::Indeterminate) => {
                    return Err(SaveError::Indeterminate { operation_id });
                }
                Some(MemorySaveFault::LoseReceiptAfterCommit) | None => {}
            }
            let incarnation = state.incarnation;
            let current = state.slots.entry(key.clone()).or_default();
            if let Some(record) = current.as_ref() {
                record.check_size(self.limits, key.location())?;
            }
            let receipt =
                SaveSlotRecord::apply(current, incarnation, prepared, SaveDurability::Volatile);
            if current.is_none() {
                state.slots.remove(&key);
            }
            let receipt = receipt?;
            if let Some(MemorySaveFault::LoseReceiptAfterCommit) = fault {
                return Err(SaveError::Indeterminate { operation_id });
            }
            Ok(receipt)
        })
    }

    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        Box::pin(async move {
            Ok(self
                .state
                .lock()
                .map_err(|_| SaveError::Aborted)?
                .slots
                .get(key)
                .and_then(Option::as_ref)
                .and_then(|record| record.inspect_operation(operation_id)))
        })
    }
}
