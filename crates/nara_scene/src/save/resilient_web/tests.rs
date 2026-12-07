use nara_app::tasks::block_on;

use super::*;
use crate::save::{MemorySaveFault, SaveCommitRequest, SaveMutation, SavePersistence, SaveSlotKey};

#[test]
fn explicit_memory_fallback_uses_volatile_storage() {
    let selection =
        LockedBackend::<MemorySaveBackend>::memory_fallback(SaveError::PermissionDenied);
    assert_eq!(selection.kind(), WebSaveBackendKind::MemoryFallback);
    assert!(matches!(
        selection.fallback_reason(),
        Some(SaveError::PermissionDenied)
    ));
    let backend = selection.backend();
    assert_eq!(
        backend.capabilities().cross_session_persistence,
        SavePersistence::Ephemeral
    );
    let key = SaveSlotKey::new("progress").unwrap();
    let operation = selection
        .new_operation_id(|_| panic!("memory cannot require crypto"))
        .unwrap();
    let initial = block_on(backend.load_slot(&key)).unwrap().unwrap();
    let receipt = block_on(backend.commit(SaveCommitRequest::new(
        key.clone(),
        Some(initial.revision),
        operation,
        SaveMutation::Delete,
    )))
    .unwrap();
    assert_eq!(
        block_on(backend.inspect_operation(&key, operation)).unwrap(),
        Some(receipt)
    );
    assert!(
        block_on(backend.load_slot(&key))
            .unwrap()
            .unwrap()
            .is_tombstone()
    );
    assert_eq!(selection.kind(), WebSaveBackendKind::MemoryFallback);
}

#[test]
fn fallback_operation_ids_are_shared_and_monotonic_across_session_stores() {
    let campaign = std::sync::Arc::new(LockedBackend::<MemorySaveBackend>::memory_fallback(
        SaveError::PermissionDenied,
    ));
    let clone = campaign.clone();
    let settings = LockedBackend::<MemorySaveBackend>::memory_fallback(SaveError::PermissionDenied);
    let allocate = |store: &LockedBackend<MemorySaveBackend>| {
        store
            .new_operation_id(|_| panic!("memory cannot require crypto"))
            .unwrap()
            .0
    };
    let first = allocate(&campaign);
    let second = allocate(&settings);
    let third = allocate(&clone);
    assert!(first < second && second < third);
}

#[test]
fn a_healthy_probe_keeps_the_same_store_after_a_failed_commit() {
    let indexed_db = MemorySaveBackend::default();
    let selection = LockedBackend::IndexedDb(indexed_db.clone());
    let backend = selection.backend();
    let key = SaveSlotKey::new("progress").unwrap();
    let commit = |baseline, id| {
        block_on(backend.commit(SaveCommitRequest::new(
            key.clone(),
            baseline,
            SaveOperationId(id),
            SaveMutation::Delete,
        )))
    };
    let first = commit(None, 1).unwrap();
    indexed_db
        .fail_next_commit(MemorySaveFault::QuotaExceeded)
        .unwrap();
    assert!(matches!(
        commit(Some(first.revision), 2),
        Err(SaveError::QuotaExceeded)
    ));
    assert_eq!(selection.kind(), WebSaveBackendKind::IndexedDb);
    assert!(selection.fallback_reason().is_none());
    assert_eq!(
        block_on(backend.load_slot(&key)).unwrap().unwrap().revision,
        first.revision
    );
    let second = commit(Some(first.revision), 3).unwrap();
    assert_eq!(
        block_on(indexed_db.inspect_operation(&key, SaveOperationId(3))).unwrap(),
        Some(second)
    );
}
