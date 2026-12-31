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
    coordinates: Option<Coordinates>,
}

type Coordinates = (Arc<str>, Arc<str>);
type StorageKey = (Option<Coordinates>, SaveSlotKey);

#[test]
fn decoded_backup_can_reenter_storage_on_drop() {
    use nara_app::tasks::block_on;
    use std::cell::RefCell;

    thread_local! {
        static REENTER: RefCell<Option<MemorySaveBackend>> = const { RefCell::new(None) };
    }
    #[derive(nara_reflect::Schema)]
    #[schema(crate = "nara_reflect", id = "test.Reentrant", version = 1)]
    struct Snapshot {
        value: u16,
    }
    impl Drop for Snapshot {
        fn drop(&mut self) {
            if let Some(backend) = REENTER.take() {
                assert!(backend.state.try_lock().is_ok(), "user Drop ran under lock");
                let other = SaveSlotKey::new("other").unwrap();
                block_on(backend.load_slot(&other)).unwrap();
            }
        }
    }
    let backend = MemorySaveBackend::default();
    let key = SaveSlotKey::new("main").unwrap();
    let value = Snapshot { value: 7 };
    let put = |id, revision| {
        SaveCommitRequest::put(key.clone(), revision, SaveOperationId(id), &value).unwrap()
    };
    let receipt = block_on(backend.commit(put(1, None))).unwrap();
    let request = put(2, Some(receipt.revision));
    REENTER.set(Some(backend.clone()));
    block_on(backend.commit(request)).unwrap();
    assert!(REENTER.take().is_none());
    assert!(
        block_on(backend.load_slot(&key))
            .unwrap()
            .unwrap()
            .backup()
            .is_some()
    );
}

#[derive(Debug, Default)]
struct MemoryState {
    incarnation: u64,
    slots: BTreeMap<StorageKey, Arc<SaveSlotRecord>>,
    fault: Option<MemorySaveFault>,
}

impl MemorySaveBackend {
    #[cfg(any(
        all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"),
        all(test, not(target_arch = "wasm32"))
    ))]
    pub(crate) fn bind_coordinates(&mut self, namespace: Arc<str>, role: Arc<str>) {
        self.coordinates = Some((namespace, role));
    }

    fn storage_key(&self, key: &SaveSlotKey) -> StorageKey {
        (self.coordinates.clone(), key.clone())
    }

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
            let storage_key = self.storage_key(key);
            let state = self.state.lock().map_err(|_| SaveError::Aborted)?;
            let incarnation = state.incarnation;
            let record = state.slots.get(&storage_key).cloned();
            drop(state);
            let capabilities = self.capabilities();
            Ok(Some(match record {
                Some(record) => {
                    record.check_size(self.limits)?;
                    Arc::unwrap_or_clone(record)
                        .into_loaded(capabilities, key.location())
                        .with_limits(self.limits)
                }
                None => LoadedSaveSlot::empty(incarnation, capabilities, key.location()),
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
            let key = self.storage_key(prepared.key());
            let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
            let fault = state.fault.take();
            match fault {
                Some(MemorySaveFault::Abort) => return Err(SaveError::Aborted),
                Some(MemorySaveFault::QuotaExceeded) => {
                    return Err(SaveError::QuotaExceeded {
                        required_bytes: None,
                        available_bytes: None,
                    });
                }
                Some(MemorySaveFault::PermissionDenied) => return Err(SaveError::PermissionDenied),
                Some(MemorySaveFault::Blocked) => return Err(SaveError::Blocked),
                Some(MemorySaveFault::VersionChange) => return Err(SaveError::VersionChange),
                Some(MemorySaveFault::Indeterminate) => {
                    return Err(SaveError::Indeterminate { operation_id });
                }
                Some(MemorySaveFault::LoseReceiptAfterCommit) | None => {}
            }
            // Pin the immutable record while a user codec runs. Only concurrent readers
            // or writers can require a copy when we take ownership again below.
            let verified = if prepared.may_rotate_primary()
                && let Some(snapshot) = state.slots.get(&key).cloned()
            {
                drop(state);
                snapshot.check_size(self.limits)?;
                let verified = prepared.verify_previous(&snapshot)?;
                drop(snapshot);
                state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                verified
            } else {
                None
            };
            if let Some(record) = state.slots.get(&key) {
                record.check_size(self.limits)?;
            }
            let mut current = state.slots.remove(&key).map(Arc::unwrap_or_clone);
            let receipt = SaveSlotRecord::apply_verified(
                &mut current,
                state.incarnation,
                prepared,
                SaveDurability::Volatile,
                verified,
            );
            // Failed CAS leaves the original record intact. Restore it before returning.
            if let Some(record) = current {
                state.slots.insert(key, Arc::new(record));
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
            let key = self.storage_key(key);
            Ok(self
                .state
                .lock()
                .map_err(|_| SaveError::Aborted)?
                .slots
                .get(&key)
                .and_then(|record| record.inspect_operation(operation_id)))
        })
    }
}
