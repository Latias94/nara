use super::*;
pub(super) fn request(expected_revision: Option<SaveRevision>, id: u128) -> ManagedImportRequest {
    ManagedImportRequest {
        expected_revision,
        operation_id: SaveOperationId(id),
        bytes: SaveStore::<MemorySaveBackend>::encode_snapshot(&Progress::new(42, 1)).unwrap(),
        policy: ManagedImportPolicy::RequireUnchanged,
    }
}
fn slot(backend: &MemorySaveBackend) -> ManagedSaveSlot<Progress, MemorySaveBackend> {
    ManagedSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()))
}
#[test]
fn export_selects_typed_backup_and_preserves_storage_identity() {
    let backend = MemorySaveBackend::default();
    backend.wipe().unwrap();
    let store = SaveStore::with_backend(backend.clone());
    let key = config().slot;
    let empty = Some(SaveRevision {
        incarnation: 1,
        revision: 0,
    });
    assert!(
        matches!(block_on(store.export_verified_async::<Progress>(&key)).unwrap(),VerifiedExport::Empty{revision} if revision==empty)
    );
    let mut slot = slot(&backend);
    assert_eq!(slot.observed_revision(), empty);
    assert!(matches!(
        slot.try_import_verified(request(None, 1)),
        Err(SaveError::Conflict { .. })
    ));
    slot.try_import_verified(request(empty, 2)).unwrap();
    slot.flush_blocking().unwrap();
    let good = request(empty, 2).bytes;
    assert!(matches!(
        store.export_verified_blocking::<Progress>(&key).unwrap(),
        VerifiedExport::Snapshot {
            source: SaveRecoverySource::Primary,
            ..
        }
    ));
    let mut bad = good.clone();
    bad[64..].fill(255);
    let digest = blake3::Hasher::new()
        .update(&bad[..32])
        .update(&bad[64..])
        .finalize();
    bad[32..64].copy_from_slice(digest.as_bytes());
    let receipt =
        block_on(store.import_async(&key, slot.observed_revision(), SaveOperationId(3), bad))
            .unwrap();
    let VerifiedExport::Snapshot {
        source,
        revision,
        bytes,
        value,
        content_digest,
    } = block_on(store.export_verified_async::<Progress>(&key)).unwrap()
    else {
        panic!()
    };
    assert_eq!(source, SaveRecoverySource::Backup(1));
    assert_eq!(revision, receipt.revision);
    assert_eq!(bytes, good);
    assert_eq!(value, Progress::new(42, 1));
    assert_eq!(content_digest, *blake3::hash(&bytes).as_bytes());
    assert!(
        decode_typed_snapshot_with_limits::<Progress>(
            &bytes,
            SaveLimits {
                max_payload_bytes: 1,
                ..Default::default()
            }
        )
        .is_err()
    );
    let receipt = block_on(store.delete_async(&key, Some(revision), SaveOperationId(4))).unwrap();
    assert!(
        matches!(store.export_verified_blocking::<Progress>(&key).unwrap(),VerifiedExport::Tombstone{revision} if revision==receipt.revision)
    );
}
#[test]
fn strict_import_never_merges_a_racing_save_or_corrupt_payload() {
    let backend = MemorySaveBackend::default();
    let mut local = slot(&backend);
    let mut writer = slot(&backend);
    let before = local.observed_revision();
    let mut corrupt = request(before, 3);
    corrupt.bytes[64] ^= 1;
    local.try_import_verified(corrupt).unwrap();
    assert!(local.flush_blocking().is_err());
    assert_eq!(local.observed_revision(), before);
    writer.checkpoint_blocking(Progress::new(9, 9)).unwrap();
    local.try_import_verified(request(before, 4)).unwrap();
    assert!(matches!(
        local.flush_blocking(),
        Err(SaveError::Conflict { .. })
    ));
    assert!(matches!(
        local.import_status(SaveOperationId(4)),
        Some(ManagedImportStatus::Conflict(_))
    ));
    assert!(!local.has_pending_write());
    assert_eq!(local.snapshot(), None);
    assert_eq!(slot(&backend).snapshot(), writer.snapshot());
    local.poll(std::time::Duration::ZERO);
    assert!(!local.has_pending_write());
    local.flush_blocking().unwrap();
    assert_eq!(local.observed_revision(), writer.observed_revision());
    assert_eq!(local.snapshot(), writer.snapshot());
    assert!(
        matches!(local.import_status(SaveOperationId(4)),Some(ManagedImportStatus::Conflict(revision)) if *revision==writer.observed_revision())
    );
    local
        .try_import_verified(request(local.observed_revision(), 5))
        .unwrap();
    local.flush_blocking().unwrap();
    assert_eq!(slot(&backend).snapshot(), Some(&Progress::new(42, 1)));
}
#[test]
fn exclusive_admission_and_observation_only_recovery() {
    for fault in [
        MemorySaveFault::Indeterminate,
        MemorySaveFault::LoseReceiptAfterCommit,
        MemorySaveFault::Abort,
    ] {
        let backend = MemorySaveBackend::default();
        let mut local =
            ManagedSaveSlot::with_store(config(), SaveStore::with_backend(backend.clone()));
        assert!(matches!(
            local.try_import_verified(request(None, 7)),
            Err(SaveError::SlotBusy)
        ));
        local.flush_blocking().unwrap();
        local.checkpoint(Progress::new(1, 0)).unwrap();
        assert!(matches!(
            local.try_import_verified(request(None, 7)),
            Err(SaveError::SlotBusy)
        ));
        local.flush_blocking().unwrap();
        let before = local.observed_revision();
        backend.fail_next_commit(fault).unwrap();
        local.try_import_verified(request(before, 7)).unwrap();
        assert!(matches!(local.delete(), Err(SaveError::SlotBusy)));
        assert!(matches!(
            local.checkpoint(Progress::new(2, 1)),
            Err(SaveError::SlotBusy)
        ));
        assert!(local.flush_blocking().is_err());
        assert_eq!(local.observed_revision(), before);
        let id = SaveOperationId(7);
        if matches!(fault, MemorySaveFault::Abort) {
            assert!(matches!(
                local.import_status(id),
                Some(ManagedImportStatus::Rejected(_))
            ));
            assert!(!local.has_pending_write());
            continue;
        }
        assert_eq!(
            local.import_status(id),
            Some(&ManagedImportStatus::Indeterminate)
        );
        assert!(local.delete().is_err());
        assert!(local.try_import_verified(request(before, 8)).is_err());
        if matches!(fault, MemorySaveFault::Indeterminate) {
            assert!(matches!(
                local.flush_blocking(),
                Err(SaveError::Indeterminate { .. })
            ));
            assert_eq!(slot(&backend).observed_revision(), before);
            continue;
        }
        local.flush_blocking().unwrap();
        let receipt = local.last_receipt().unwrap();
        assert_eq!(receipt.operation_id, id);
        assert_eq!(
            local.import_status(id),
            Some(&ManagedImportStatus::Committed(receipt))
        );
        assert_eq!(local.observed_revision(), Some(receipt.revision));
        assert_eq!(local.snapshot(), Some(&Progress::new(42, 1)));
    }
}

#[test]
fn recovered_import_refreshes_a_newer_checkpoint_without_replaying() {
    let backend = MemorySaveBackend::default();
    let mut local = slot(&backend);
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    local
        .try_import_verified(request(local.observed_revision(), 21))
        .unwrap();
    assert!(local.flush_blocking().is_err());
    let mut writer = slot(&backend);
    writer.checkpoint_blocking(Progress::new(12, 3)).unwrap();
    local.flush_blocking().unwrap();
    let receipt = local.last_receipt().unwrap();
    local.poll(std::time::Duration::ZERO);
    assert!(!local.has_pending_write());
    local.flush_blocking().unwrap();
    assert_eq!(
        local.import_status(SaveOperationId(21)),
        Some(&ManagedImportStatus::Committed(receipt))
    );
    assert_eq!(local.observed_revision(), writer.observed_revision());
    assert_eq!(local.snapshot(), writer.snapshot());
}

#[test]
fn explicit_recovery_resubmits_only_the_uncertain_cas() {
    for race in [false, true] {
        let backend = MemorySaveBackend::default();
        let mut local = slot(&backend);
        let id = SaveOperationId(99);
        backend
            .fail_next_commit(MemorySaveFault::Indeterminate)
            .unwrap();
        local
            .try_import_verified(request(local.observed_revision(), id.0))
            .unwrap();
        assert!(matches!(
            local.flush_blocking(),
            Err(SaveError::Indeterminate { .. })
        ));
        assert!(
            local
                .retry_indeterminate_import(SaveOperationId(100))
                .is_err()
        );
        if race {
            slot(&backend)
                .checkpoint_blocking(Progress::new(9, 2))
                .unwrap();
        }
        local.retry_indeterminate_import(id).unwrap();
        if race {
            assert!(matches!(
                local.flush_blocking(),
                Err(SaveError::Conflict { .. })
            ));
            assert_eq!(slot(&backend).snapshot(), Some(&Progress::new(9, 2)));
        } else {
            local.flush_blocking().unwrap();
            assert_eq!(local.last_receipt().unwrap().operation_id, id);
            assert_eq!(slot(&backend).snapshot(), Some(&Progress::new(42, 1)));
        }
        assert!(!local.has_pending_write());
    }
}

#[test]
fn failed_automatic_refresh_preserves_first_unreported_import_conflict() {
    let backend = MemorySaveBackend::default();
    let abort_load = Arc::new(AtomicBool::new(false));
    let mut local = DesktopSaveSlot::with_store_blocking(
        config(),
        SaveStore::with_backend(InspectFault {
            backend: backend.clone(),
            blocked: Default::default(),
            inspections: Default::default(),
            abort_load: abort_load.clone(),
        }),
    );
    let before = local.observed_revision();
    slot(&backend)
        .checkpoint_blocking(Progress::new(8, 9))
        .unwrap();
    abort_load.store(true, Ordering::Relaxed);
    local.try_import_verified(request(before, 92)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        local.poll(Duration::ZERO);
        if local.status() == &SaveSlotStatus::Error(SaveError::Aborted.to_string()) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{:?}", local.status());
        std::thread::yield_now();
    }
    assert!(matches!(
        local.flush_blocking(),
        Err(SaveError::Conflict { .. })
    ));
}
