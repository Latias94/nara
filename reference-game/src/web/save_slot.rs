use std::sync::Mutex;

use nara::{
    prelude::Schema,
    save::{
        LoadedSave, LoadedSaveSlot, SaveBackend, SaveCommitReceipt, SaveCommitRequest, SaveError,
        SaveOperationId, SaveRevision, SaveSlotKey, SaveStore,
    },
};

/// Serializes writes for one browser slot and retains its original CAS baseline across recovery.
/// A newer queued checkpoint can replace one that has yet to start.
pub(crate) struct WebSaveSlot<B> {
    store: SaveStore<B>,
    key: SaveSlotKey,
    state: Mutex<SlotState>,
}

struct SlotState {
    initial: Option<LoadedSaveSlot>,
    revision: Option<SaveRevision>,
    writing: bool,
    pending: Option<SaveCommitRequest>,
    unresolved: Option<(Option<SaveRevision>, SaveOperationId)>,
    conflict: Option<Conflict>,
    receipt: Option<SaveCommitReceipt>,
    error: Option<String>,
}

enum Conflict {
    Reload,
    Ready(LoadedSaveSlot),
    InvalidSnapshot,
}

impl SlotState {
    fn blocked_by_conflict(&self) -> bool {
        matches!(
            self.conflict,
            Some(Conflict::Ready(_) | Conflict::InvalidSnapshot)
        )
    }

    fn confirm(&mut self, receipt: SaveCommitReceipt) {
        self.revision = Some(receipt.revision);
        self.receipt = Some(receipt);
    }
}

impl<B: SaveBackend> WebSaveSlot<B> {
    pub(super) async fn load(backend: B, slot: &str) -> Result<Self, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let initial = backend.load_slot(&key).await?;
        let revision = initial.as_ref().map(|slot| slot.revision);
        Ok(Self {
            store: SaveStore::with_backend(backend),
            key,
            state: Mutex::new(SlotState {
                initial,
                revision,
                writing: false,
                pending: None,
                unresolved: None,
                conflict: None,
                receipt: None,
                error: None,
            }),
        })
    }

    pub(super) fn backend(&self) -> &B {
        self.store.backend()
    }

    pub(crate) fn load_with_backup<T: Schema>(
        &self,
        slot: &str,
    ) -> Result<LoadedSave<T>, SaveError> {
        self.check_slot(slot)?;
        let raw = self
            .state
            .lock()
            .map_err(|_| SaveError::Aborted)?
            .initial
            .take()
            .ok_or_else(|| SaveError::NotFound(self.key.location()))?;
        raw.decode()?.require_value(&self.key)
    }

    pub(super) fn enqueue<T: Schema>(
        &self,
        slot: &str,
        operation_id: SaveOperationId,
        value: &T,
    ) -> Result<(), SaveError> {
        self.check_slot(slot)?;
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        if state.blocked_by_conflict() {
            return Err(SaveError::Conflict {
                current_revision: state.revision,
            });
        }
        state.pending = Some(SaveCommitRequest::put(
            self.key.clone(),
            None,
            operation_id,
            value,
        )?);
        Ok(())
    }

    pub(crate) fn receipt(&self, operation_id: SaveOperationId) -> Option<SaveCommitReceipt> {
        self.state
            .lock()
            .ok()?
            .receipt
            .filter(|receipt| receipt.operation_id == operation_id)
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.state.lock().ok()?.error.clone()
    }

    pub(crate) fn take_conflict<T: Schema>(
        &self,
    ) -> Result<Option<LoadedSave<Option<T>>>, SaveError> {
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        let Some(Conflict::Ready(raw)) = &state.conflict else {
            return Ok(None);
        };
        let loaded = match raw.decode() {
            Ok(loaded) => loaded,
            Err(error) => {
                // Leave this revision blocked if the game cannot merge its snapshot.
                state.conflict = Some(Conflict::InvalidSnapshot);
                state.error = Some(error.to_string());
                return Err(error);
            }
        };
        state.conflict = None;
        state.pending = None;
        state.error = None;
        Ok(Some(loaded))
    }

    pub(super) fn begin_write(&self) -> Result<bool, SaveError> {
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        if state.writing || state.blocked_by_conflict() {
            return Ok(false);
        }
        state.writing = true;
        state.error = None;
        Ok(true)
    }

    pub(super) fn waiting_for_recovery(&self) -> Result<bool, SaveError> {
        let state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        Ok(!state.writing
            && (state.unresolved.is_some() || matches!(state.conflict, Some(Conflict::Reload))))
    }

    pub(super) async fn write(&self, take_change_hint: impl Fn() -> bool) {
        if let Err(error) = self.write_checkpoints(take_change_hint).await {
            if let Ok(mut state) = self.state.lock() {
                state.writing = false;
                state.error = Some(error.to_string());
            }
            if !matches!(error, SaveError::Indeterminate { .. }) {
                eprintln!("Night Relay could not save {}: {error}", self.key.as_str());
            }
        }
    }

    async fn write_checkpoints(
        &self,
        take_change_hint: impl Fn() -> bool,
    ) -> Result<(), SaveError> {
        loop {
            let (unresolved, needs_reload) = {
                let state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                (
                    state.unresolved,
                    matches!(state.conflict, Some(Conflict::Reload)),
                )
            };
            if let Some((expected_revision, operation_id)) = unresolved {
                let result = self
                    .store
                    .recover_commit_async(&self.key, expected_revision, operation_id)
                    .await;
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                match result {
                    Ok(receipt) => {
                        state.unresolved = None;
                        state.confirm(receipt);
                    }
                    Err(SaveError::Conflict { .. }) => {
                        state.unresolved = None;
                        state.conflict = Some(Conflict::Reload);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            if needs_reload || take_change_hint() {
                let raw = self
                    .backend()
                    .load_slot(&self.key)
                    .await?
                    .ok_or(SaveError::Aborted)?;
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                if needs_reload || state.revision != Some(raw.revision) {
                    state.revision = Some(raw.revision);
                    state.error = Some(
                        SaveError::Conflict {
                            current_revision: state.revision,
                        }
                        .to_string(),
                    );
                    state.conflict = Some(Conflict::Ready(raw));
                    state.writing = false;
                    return Ok(());
                }
            }
            let request = {
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                let Some(mut request) = state.pending.take() else {
                    state.writing = false;
                    return Ok(());
                };
                request.expected_revision = state.revision;
                request
            };
            let result = self.backend().commit(request.clone()).await;
            let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
            match result {
                Ok(receipt) => state.confirm(receipt),
                Err(SaveError::Indeterminate { .. } | SaveError::OperationAlreadyCommitted(_)) => {
                    state.unresolved = Some((request.expected_revision, request.operation_id));
                }
                Err(SaveError::Conflict { .. }) => {
                    state.pending.get_or_insert(request);
                    state.conflict = Some(Conflict::Reload);
                }
                Err(error) => {
                    state.pending.get_or_insert(request);
                    return Err(error);
                }
            }
        }
    }

    fn check_slot(&self, slot: &str) -> Result<(), SaveError> {
        if slot != self.key.as_str() {
            return Err(SaveError::InvalidSlot(slot.to_owned()));
        }
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use nara::{
        save::{MemorySaveBackend, MemorySaveFault},
        tasks::block_on,
    };

    use super::*;
    use crate::campaign::{PROGRESS_SLOT, SaveSnapshot};

    fn write_queued(slot: &WebSaveSlot<MemorySaveBackend>) {
        assert!(slot.begin_write().unwrap());
        // The CAS path also works in browsers without BroadcastChannel.
        block_on(slot.write(|| false));
    }

    #[test]
    fn web_progress_merges_a_cross_tab_conflict_and_retries_without_a_new_clear() {
        let backend = MemorySaveBackend::default();
        let remote = SaveStore::with_backend(backend.clone());
        let key = SaveSlotKey::new(PROGRESS_SLOT).unwrap();
        let initial = SaveSnapshot {
            sector_one_best_ms: Some(6_000),
            sector_two_best_ms: Some(9_000),
        };
        let baseline = remote
            .commit(&key, None, SaveOperationId(1), &initial)
            .unwrap();
        let slot = block_on(WebSaveSlot::load(backend, PROGRESS_SLOT)).unwrap();
        let mut progress = slot
            .load_with_backup::<SaveSnapshot>(PROGRESS_SLOT)
            .unwrap()
            .value;
        progress.sector_one_best_ms = Some(4_000);
        let original = SaveOperationId(2);
        slot.enqueue(PROGRESS_SLOT, original, &progress).unwrap();
        let remote_progress = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: Some(8_000),
        };
        let remote_commit = remote
            .commit(
                &key,
                Some(baseline.revision),
                SaveOperationId(3),
                &remote_progress,
            )
            .unwrap();
        write_queued(&slot);
        assert!(slot.receipt(original).is_none());

        let retry = SaveOperationId(4);
        assert!(
            progress
                .retry_web_conflict(&slot, |merged| slot.enqueue(PROGRESS_SLOT, retry, merged))
                .unwrap()
        );
        write_queued(&slot);
        let receipt = slot.receipt(retry).unwrap();
        let expected = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            ..remote_progress
        };
        assert_eq!(progress, expected);
        assert_eq!(
            receipt.revision.revision,
            remote_commit.revision.revision + 1
        );
        assert_eq!(
            block_on(remote.load_async::<SaveSnapshot>(&key))
                .unwrap()
                .value,
            Some(expected)
        );
    }

    #[test]
    fn web_progress_rebases_after_its_indeterminate_receipt_is_evicted() {
        let backend = MemorySaveBackend::default();
        let remote = SaveStore::with_backend(backend.clone());
        let key = SaveSlotKey::new(PROGRESS_SLOT).unwrap();
        let baseline = block_on(remote.load_async::<SaveSnapshot>(&key))
            .unwrap()
            .revision;
        let slot = block_on(WebSaveSlot::load(backend.clone(), PROGRESS_SLOT)).unwrap();
        let mut progress = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            sector_two_best_ms: None,
        };
        let original = SaveOperationId(1);
        backend
            .fail_next_commit(MemorySaveFault::Indeterminate)
            .unwrap();
        slot.enqueue(PROGRESS_SLOT, original, &progress).unwrap();
        write_queued(&slot);
        assert!(slot.waiting_for_recovery().unwrap());
        assert!(slot.error().unwrap().contains("indeterminate"));

        // Model a browser transaction that completes after the caller loses its result.
        let late = remote.commit(&key, baseline, original, &progress).unwrap();
        let mut revision = late.revision;
        let remote_progress = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: Some(8_000),
        };
        // Sixteen subsequent commits evict the original receipt.
        for id in 2..=17 {
            revision = remote
                .commit(&key, Some(revision), SaveOperationId(id), &remote_progress)
                .unwrap()
                .revision;
        }
        assert!(
            block_on(remote.inspect_operation_async(&key, original))
                .unwrap()
                .is_none()
        );

        write_queued(&slot);
        assert!(!slot.waiting_for_recovery().unwrap());
        let retry = SaveOperationId(18);
        assert!(
            progress
                .retry_web_conflict(&slot, |merged| slot.enqueue(PROGRESS_SLOT, retry, merged))
                .unwrap()
        );
        write_queued(&slot);
        let loaded = block_on(remote.load_async::<SaveSnapshot>(&key)).unwrap();
        assert_eq!(
            loaded.value,
            Some(SaveSnapshot {
                sector_one_best_ms: Some(4_000),
                ..remote_progress
            })
        );
        assert_eq!(loaded.revision, Some(slot.receipt(retry).unwrap().revision));
        assert_eq!(loaded.revision.unwrap().revision, revision.revision + 1);
        assert!(slot.error().is_none());
    }
}
