use std::{sync::Barrier, thread};

use nara_app::tasks::block_on;
use nara_reflect::Schema;

use super::*;

#[derive(Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.Progress", version = 1)]
pub(super) struct Progress {
    pub checkpoint: u16,
}

#[derive(Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.Progress", version = 2)]
pub(super) struct ProgressV2 {
    pub checkpoint: u16,
    pub finished: bool,
}

type Store = SaveStore<MemorySaveBackend>;

#[cfg(any(unix, windows))]
#[test]
fn blocking_writes_replay_indeterminate_requests_once() {
    let backend = MemorySaveBackend::default();
    let store = Store::with_backend(backend.clone());
    let mut fault = MemorySaveFault::Indeterminate;
    for expected in [1, 4] {
        backend.fail_next_commit(fault).unwrap();
        let saved = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
        assert_eq!(saved.revision.revision, expected);

        backend.fail_next_commit(fault).unwrap();
        let overwritten = store
            .overwrite("slot", &Progress { checkpoint: 2 })
            .unwrap();
        assert_eq!(overwritten.revision.revision, expected + 1);
        assert_eq!(store.load::<Progress>("slot").unwrap().checkpoint, 2);

        backend.fail_next_commit(fault).unwrap();
        let deleted = store.delete("slot").unwrap();
        assert_eq!(deleted.revision.revision, expected + 2);
        assert!(matches!(
            store.load::<Progress>("slot"),
            Err(SaveError::NotFound(_))
        ));
        fault = MemorySaveFault::LoseReceiptAfterCommit;
    }
}

#[cfg(any(unix, windows))]
#[test]
fn receipt_confirmation_retries_without_replaying_a_published_write() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    #[derive(Default)]
    struct Backend {
        memory: MemorySaveBackend,
        deny_confirmation: AtomicBool,
        commits: AtomicUsize,
    }

    impl SaveBackend for Backend {
        fn capabilities(&self) -> SaveCapabilities {
            self.memory.capabilities()
        }

        fn load_slot<'a>(
            &'a self,
            key: &'a SaveSlotKey,
        ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
            self.memory.load_slot(key)
        }

        fn commit(
            &self,
            request: SaveCommitRequest,
        ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
            self.commits.fetch_add(1, Relaxed);
            self.memory.commit(request)
        }

        fn inspect_operation<'a>(
            &'a self,
            key: &'a SaveSlotKey,
            operation_id: SaveOperationId,
        ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
            Box::pin(async move {
                let receipt = self.memory.inspect_operation(key, operation_id).await?;
                if receipt.is_some() && self.deny_confirmation.load(Relaxed) {
                    return Err(SaveError::ReceiptPresentButUnconfirmed { operation_id });
                }
                Ok(receipt)
            })
        }
    }

    let store = SaveStore::with_backend(Backend::default());
    let backend = store.backend();
    let key = SaveSlotKey::new("slot").unwrap();
    let first = store
        .save(key.as_str(), &Progress { checkpoint: 1 })
        .unwrap();
    backend
        .memory
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    backend.deny_confirmation.store(true, Relaxed);
    let Err(SaveError::Indeterminate { operation_id }) =
        store.save(key.as_str(), &Progress { checkpoint: 2 })
    else {
        panic!("the second receipt must remain unconfirmed");
    };
    assert!(matches!(
        store.save(key.as_str(), &Progress { checkpoint: 3 }),
        Err(SaveError::Indeterminate { operation_id: pending }) if pending == operation_id
    ));
    assert_eq!(backend.commits.load(Relaxed), 2);
    assert_eq!(store.load::<Progress>(key.as_str()).unwrap().checkpoint, 2);
    backend.deny_confirmation.store(false, Relaxed);
    let next = store
        .save(key.as_str(), &Progress { checkpoint: 3 })
        .unwrap();
    let recovered = block_on(store.inspect_operation_async(&key, operation_id))
        .unwrap()
        .unwrap();
    assert_eq!(backend.commits.load(Relaxed), 3);
    assert_eq!(recovered.revision.revision, first.revision.revision + 1);
    assert_eq!(next.revision.revision, recovered.revision.revision + 1);
    assert_eq!(store.load::<Progress>(key.as_str()).unwrap().checkpoint, 3);
}

#[test]
fn golden_nsav_v1() {
    let unsupported = b"NSAV\x02\0\x01\0\0\0\0\0\x02\0\0\0\xfe\xf8\xf2\x92\xba\xcd\x3d\xfa\xe3\xe8\x18\x1c\x42\x85\x1f\xb5\x7d\x9c\xdb\x72\x67\xde\x83\x13\xff\x0c\x1e\x73\x64\xf0\xb5\xd8\x06\x65\xe7\xf0\x53\x7f\x1f\xa3\x51\x4c\x7e\x04\xe6\x4a\xf8\x70\x87\x02";
    assert!(matches!(
        wire::SaveFile::parse_with_limits(unsupported, Default::default(), || panic!(
            "valid v1 envelope"
        )),
        Err(SaveError::UnsupportedFormatVersion(2))
    ));
    let golden = b"NSAV\x01\0\x01\0\0\0\0\0\x02\0\0\0\
        \x40\x38\x3d\xa2\x6c\x22\xc2\xd6\xfd\xe3\x97\x3d\x40\x2f\xb2\x12\
        \x69\x2e\xce\xe9\x5e\x93\x5f\xa6\x69\x60\x7b\x12\x16\x12\x52\xe3\
        \xea\x7d\xdc\xd6\x9c\x44\x12\xf2\x65\xee\x94\xef\xe7\x7a\x62\x61\
        \x87\x02";
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("portable").unwrap();
    let expected = Progress { checkpoint: 263 };
    assert_eq!(Store::encode_snapshot(&expected).unwrap(), golden);
    block_on(async {
        let receipt = store
            .import_async(&key, None, SaveOperationId(1), golden.to_vec())
            .await
            .unwrap();
        let snapshot = store.load_async::<Progress>(&key).await.unwrap();
        assert_eq!(snapshot.value, Some(expected));
        assert_eq!(snapshot.revision, Some(receipt.revision));
        assert_eq!(
            snapshot.capabilities.cross_session_persistence,
            SavePersistence::Ephemeral
        );
        assert_eq!(
            store.export_async(&key).await.unwrap().as_deref(),
            Some(golden.as_slice())
        );
    });
}

#[test]
fn expanded_collection_budget_follows_typed_import_and_backup_rotation() {
    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "game.Tiles", version = 1, transparent)]
    struct Tiles(Vec<u8>);

    let count = DEFAULT_MAX_COLLECTION_ELEMENTS + 1;
    let limits = SaveLimits::new(count + 4, count).unwrap();
    let store = Store::with_backend(MemorySaveBackend::default()).with_limits(limits);
    let first = Tiles(vec![0; count]);
    let bytes = Store::encode_snapshot_with_limits(&first, limits).unwrap();
    let key = SaveSlotKey::new("tiles").unwrap();
    block_on(async {
        let receipt = store
            .import_typed_async::<Tiles>(&key, None, SaveOperationId(1), bytes.clone())
            .await
            .unwrap();
        let loaded = store
            .load_async::<Tiles>(&key)
            .await
            .unwrap()
            .value
            .unwrap();
        assert!(loaded.0 == first.0);
        store
            .commit_async(
                &key,
                Some(receipt.revision),
                SaveOperationId(2),
                &Tiles(vec![1]),
            )
            .await
            .unwrap();
        let raw = store.backend().load_slot(&key).await.unwrap().unwrap();
        assert!(raw.backup() == Some(bytes.as_slice()));
    });
}

#[test]
fn an_oversized_collection_cannot_replace_a_readable_save() {
    #[derive(Debug, PartialEq, Schema)]
    #[schema(crate = "nara_reflect", id = "game.Inventory", version = 1)]
    struct Inventory {
        carried: Vec<u32>,
        stored: Vec<u32>,
    }

    let store = Store::with_backend(MemorySaveBackend::default()).with_limits(crate::SaveLimits {
        max_collection_elements: 65_536,
        ..Default::default()
    });
    let key = SaveSlotKey::new("inventory").unwrap();
    let mut inventory = Inventory {
        carried: vec![0; 40_000],
        stored: vec![0; 25_536],
    };
    block_on(async {
        let receipt = store
            .commit_async(&key, None, SaveOperationId(1), &inventory)
            .await
            .unwrap();
        let saved = store.export_async(&key).await.unwrap().unwrap();
        assert_eq!(&saved[..4], b"NSAV");

        inventory.stored.push(0);
        assert!(matches!(
            store.commit_async(&key, Some(receipt.revision), SaveOperationId(2), &inventory).await,
            Err(SaveError::Codec(error)) if error.to_string().contains("collection element budget exceeded")
        ));
        inventory.stored.pop();
        let loaded = store.load_async::<Inventory>(&key).await.unwrap();
        assert_eq!(loaded.value, Some(inventory));
        assert_eq!(loaded.revision, Some(receipt.revision));
        assert_eq!(store.export_async(&key).await.unwrap(), Some(saved));
    });
}

#[test]
fn concurrent_sessions_get_one_receipt_and_one_conflict() {
    let backend = MemorySaveBackend::default();
    let store = Store::with_backend(backend.clone());
    let key = SaveSlotKey::new("progress").unwrap();
    let started = store
        .commit(&key, None, SaveOperationId(1), &Progress { checkpoint: 1 })
        .unwrap();
    let barrier = Barrier::new(2);
    let (first, second) = thread::scope(|scope| {
        let attempt = |identity| {
            let session = Store::with_backend(backend.clone());
            let loaded = block_on(session.load_async::<Progress>(&key)).unwrap();
            assert_eq!(loaded.revision, Some(started.revision));
            barrier.wait();
            session.commit(
                &key,
                loaded.revision,
                SaveOperationId(identity),
                &Progress {
                    checkpoint: identity as u16,
                },
            )
        };
        let left = scope.spawn(move || attempt(2));
        let right = scope.spawn(move || attempt(3));
        (left.join().unwrap(), right.join().unwrap())
    });
    let (winner, Err(SaveError::Conflict { current_revision })) = (match (first, second) {
        (Ok(receipt), failure) | (failure, Ok(receipt)) => (receipt, failure),
        attempts => panic!("expected exactly one successful commit: {attempts:?}"),
    }) else {
        panic!("the losing commit must report a conflict");
    };
    assert_eq!(current_revision, Some(winner.revision));
    assert_eq!(winner.revision.revision, 2);
    assert_eq!(
        store.load::<Progress>(key.as_str()).unwrap().checkpoint,
        winner.operation_id.0 as u16
    );
}

#[test]
fn blocking_session_keeps_its_loaded_baseline_on_conflict() {
    let backend = MemorySaveBackend::default();
    let first = Store::with_backend(backend.clone());
    let second = Store::with_backend(backend);
    first.save("progress", &Progress { checkpoint: 1 }).unwrap();
    assert_eq!(second.load::<Progress>("progress").unwrap().checkpoint, 1);
    let winner = first.save("progress", &Progress { checkpoint: 2 }).unwrap();
    for _ in 0..2 {
        assert!(
            matches!(second.save("progress", &Progress { checkpoint: 3 }),
            Err(SaveError::Conflict { current_revision: Some(current) }) if current == winner.revision)
        );
    }
    assert_eq!(second.load::<Progress>("progress").unwrap().checkpoint, 2);
    assert_eq!(
        second
            .save("progress", &Progress { checkpoint: 3 })
            .unwrap()
            .revision
            .revision,
        3
    );
}

#[test]
fn failed_transactions_leave_data_revision_and_receipts_intact() {
    use MemorySaveFault::*;

    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    let first = store
        .commit(&key, None, SaveOperationId(1), &Progress { checkpoint: 1 })
        .unwrap();
    block_on(async {
        for (index, fault) in [
            Abort,
            QuotaExceeded,
            PermissionDenied,
            Blocked,
            VersionChange,
            Indeterminate,
        ]
        .into_iter()
        .enumerate()
        {
            let operation_id = SaveOperationId(index as u128 + 2);
            store.backend().fail_next_commit(fault).unwrap();
            let result = store
                .commit_async(
                    &key,
                    Some(first.revision),
                    operation_id,
                    &Progress { checkpoint: 2 },
                )
                .await;
            match fault {
                Abort => assert!(matches!(result, Err(SaveError::Aborted))),
                QuotaExceeded => assert!(matches!(result, Err(SaveError::QuotaExceeded))),
                PermissionDenied => assert!(matches!(result, Err(SaveError::PermissionDenied))),
                Blocked => assert!(matches!(result, Err(SaveError::Blocked))),
                VersionChange => assert!(matches!(result, Err(SaveError::VersionChange))),
                Indeterminate => assert!(
                    matches!(result, Err(SaveError::Indeterminate { operation_id: id }) if id == operation_id)
                ),
                LoseReceiptAfterCommit => unreachable!(),
            }
            let loaded = store.load_async::<Progress>(&key).await.unwrap();
            assert_eq!(loaded.value, Some(Progress { checkpoint: 1 }));
            assert_eq!(loaded.revision, Some(first.revision));
            assert_eq!(
                store
                    .inspect_operation_async(&key, operation_id)
                    .await
                    .unwrap(),
                None
            );
            if matches!(fault, Indeterminate) {
                assert!(matches!(
                    store.recover_commit_async(&key, Some(first.revision), operation_id).await,
                    Err(SaveError::Indeterminate { operation_id: id }) if id == operation_id
                ));
            }
        }
        assert_eq!(
            store
                .inspect_operation_async(&key, first.operation_id)
                .await
                .unwrap(),
            Some(first)
        );
    });
}

#[test]
fn lost_acknowledgement_recovers_exact_receipt_without_replay() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    block_on(async {
        let first = store
            .commit_async(&key, None, SaveOperationId(1), &Progress { checkpoint: 1 })
            .await
            .unwrap();
        let operation_id = SaveOperationId(2);
        store
            .backend()
            .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
            .unwrap();
        let expected = Progress { checkpoint: 2 };
        assert!(
            matches!(store.commit_async(&key, Some(first.revision), operation_id, &expected).await,
            Err(SaveError::Indeterminate { operation_id: id }) if id == operation_id)
        );
        let receipt = SaveCommitReceipt {
            operation_id,
            revision: SaveRevision {
                incarnation: first.revision.incarnation,
                revision: 2,
            },
            durability: SaveDurability::Volatile,
        };
        assert_eq!(
            store
                .recover_commit_async(&key, Some(first.revision), operation_id)
                .await
                .unwrap(),
            receipt
        );
        assert!(
            matches!(store.commit_async(&key, Some(receipt.revision), operation_id, &expected).await,
            Err(SaveError::OperationAlreadyCommitted(id)) if id == operation_id)
        );
        let actual = store.load_async::<Progress>(&key).await.unwrap();
        assert_eq!(actual.value, Some(expected));
        assert_eq!(actual.revision, Some(receipt.revision));
    });
}

#[test]
fn tombstone_and_wipe_prevent_aba() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    let value = Progress { checkpoint: 1 };
    block_on(async {
        let first = store
            .commit_async(&key, None, SaveOperationId(1), &value)
            .await
            .unwrap();
        let deleted = store
            .delete_async(&key, Some(first.revision), SaveOperationId(2))
            .await
            .unwrap();
        let tombstone = store.backend().load_slot(&key).await.unwrap().unwrap();
        assert!(tombstone.is_tombstone());
        assert_eq!(tombstone.revision, deleted.revision);
        for stale in [None, Some(first.revision)] {
            assert!(
                matches!(store.commit_async(&key, stale, SaveOperationId(3), &value).await,
                Err(SaveError::Conflict { current_revision: Some(current) }) if current == deleted.revision)
            );
        }
        let recreated = store
            .commit_async(&key, Some(deleted.revision), SaveOperationId(4), &value)
            .await
            .unwrap();
        assert_eq!(recreated.revision.revision, 3);
        assert_eq!(recreated.revision.incarnation, first.revision.incarnation);
        assert_eq!(
            store
                .inspect_operation_async(&key, deleted.operation_id)
                .await
                .unwrap(),
            Some(deleted)
        );
        store.backend().wipe().unwrap();
        assert!(matches!(
            store
                .commit_async(&key, Some(first.revision), SaveOperationId(5), &value)
                .await,
            Err(SaveError::Conflict {
                current_revision: Some(SaveRevision { revision: 0, .. })
            })
        ));
        let fresh = store
            .commit_async(&key, None, SaveOperationId(6), &value)
            .await
            .unwrap();
        assert_eq!(fresh.revision.revision, first.revision.revision);
        assert_ne!(fresh.revision.incarnation, first.revision.incarnation);
        assert!(
            matches!(store.commit_async(&key, Some(first.revision), SaveOperationId(7), &value).await,
            Err(SaveError::Conflict { current_revision: Some(current) }) if current == fresh.revision)
        );
        assert_eq!(
            store
                .inspect_operation_async(&key, first.operation_id)
                .await
                .unwrap(),
            None
        );
    });
}

#[test]
fn observed_empty_baseline_cannot_cross_a_storage_wipe() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    let value = Progress { checkpoint: 1 };
    block_on(async {
        let stale = store.load_async::<Progress>(&key).await.unwrap();
        assert_eq!(stale.revision.unwrap().revision, 0);
        assert!(stale.value.is_none());
        store.backend().wipe().unwrap();
        let current = store.load_async::<Progress>(&key).await.unwrap();
        assert_ne!(current.revision, stale.revision);
        assert!(
            matches!(store.commit_async(&key, stale.revision, SaveOperationId(1), &value).await,
            Err(SaveError::Conflict { current_revision }) if current_revision == current.revision)
        );
        let receipt = store
            .commit_async(&key, current.revision, SaveOperationId(2), &value)
            .await
            .unwrap();
        assert_eq!(
            receipt.revision.incarnation,
            current.revision.unwrap().incarnation
        );
        assert_eq!(receipt.revision.revision, 1);
    });
}

#[test]
fn portable_import_keeps_a_valid_backup_and_typed_import_validates_before_rotation() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    let good = Store::encode_snapshot(&Progress { checkpoint: 7 }).unwrap();
    let malformed = wire::encode(
        wire::SaveSchema::of::<Progress>().unwrap(),
        &[0xff],
        Default::default(),
    )
    .unwrap();
    block_on(async {
        let first = store
            .import_async(&key, None, SaveOperationId(1), good.clone())
            .await
            .unwrap();
        let second = store
            .import_async(
                &key,
                Some(first.revision),
                SaveOperationId(2),
                malformed.clone(),
            )
            .await
            .unwrap();
        let third = store
            .import_async(
                &key,
                Some(second.revision),
                SaveOperationId(3),
                malformed.clone(),
            )
            .await
            .unwrap();
        let recovered = store.load_async::<Progress>(&key).await.unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.value.unwrap().checkpoint, 7);
        assert!(matches!(
            store
                .import_typed_async::<Progress>(
                    &key,
                    Some(third.revision),
                    SaveOperationId(4),
                    malformed
                )
                .await,
            Err(SaveError::Decode { .. })
        ));
        let fourth = store
            .import_typed_async::<Progress>(&key, Some(third.revision), SaveOperationId(5), good)
            .await
            .unwrap();
        let newer = Store::encode_snapshot(&Progress { checkpoint: 8 }).unwrap();
        store
            .import_typed_async::<Progress>(&key, Some(fourth.revision), SaveOperationId(6), newer)
            .await
            .unwrap();
        let raw = store.backend().load_slot(&key).await.unwrap().unwrap();
        assert_eq!(
            raw.backup(),
            Some(
                Store::encode_snapshot(&Progress { checkpoint: 7 })
                    .unwrap()
                    .as_slice()
            )
        );
    });
}

#[test]
fn preflight_evidence_rejects_changed_primary_even_at_the_same_revision() {
    let key = SaveSlotKey::new("progress").unwrap();
    let mut record = None;
    let first = SaveCommitRequest::put(
        key.clone(),
        None,
        SaveOperationId(1),
        &Progress { checkpoint: 1 },
    )
    .unwrap()
    .prepare()
    .unwrap();
    let receipt = SaveSlotRecord::apply(&mut record, 19, first, SaveDurability::Volatile).unwrap();
    let request = SaveCommitRequest::put(
        key.clone(),
        Some(receipt.revision),
        SaveOperationId(2),
        &Progress { checkpoint: 2 },
    )
    .unwrap()
    .prepare()
    .unwrap();
    let evidence = request
        .verify_previous(record.as_ref().unwrap())
        .unwrap()
        .unwrap();
    let mut changed_bytes = record.unwrap().encode();
    let replacement = Store::encode_snapshot(&Progress { checkpoint: 3 }).unwrap();
    let primary_offset = changed_bytes.len() - replacement.len();
    changed_bytes[primary_offset..].copy_from_slice(&replacement);
    let mut changed = Some(SaveSlotRecord::decode(&changed_bytes, key.location()).unwrap());
    assert!(
        matches!(SaveSlotRecord::apply_verified(&mut changed, 19, request, SaveDurability::Volatile, Some(evidence)), Err(SaveError::Conflict { current_revision: Some(current) }) if current == receipt.revision)
    );
    assert_eq!(changed.unwrap().encode(), changed_bytes);
}

#[test]
fn bounded_receipts_retain_recent_revisions_and_evict_old_ones() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    block_on(async {
        let mut revision = None;
        for operation in 1..=40 {
            let receipt = store
                .commit_async(
                    &key,
                    revision,
                    SaveOperationId(operation),
                    &Progress { checkpoint: 1 },
                )
                .await
                .unwrap();
            revision = Some(receipt.revision);
            assert_eq!(
                store
                    .inspect_operation_async(&key, receipt.operation_id)
                    .await
                    .unwrap(),
                Some(receipt)
            );
        }
        assert_eq!(
            store
                .inspect_operation_async(&key, SaveOperationId(1))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .inspect_operation_async(&key, SaveOperationId(39))
                .await
                .unwrap()
                .unwrap()
                .revision
                .revision,
            39
        );
    });
}

#[test]
fn evicted_receipt_reports_the_current_revision_as_a_conflict() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    let operation = SaveOperationId(2);
    let snapshot = Progress { checkpoint: 7 };
    block_on(async {
        let baseline = store
            .commit_async(&key, None, SaveOperationId(1), &snapshot)
            .await
            .unwrap()
            .revision;
        store
            .backend()
            .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
            .unwrap();
        assert!(matches!(
            store.commit_async(&key, Some(baseline), operation, &snapshot).await,
            Err(SaveError::Indeterminate { operation_id }) if operation_id == operation
        ));
        let loaded = store.load_async::<Progress>(&key).await.unwrap();
        let mut latest = loaded.revision;
        for next in 3..=20 {
            latest = Some(
                store
                    .commit_async(&key, latest, SaveOperationId(next), &snapshot)
                    .await
                    .unwrap()
                    .revision,
            );
        }
        assert_eq!(
            store
                .inspect_operation_async(&key, operation)
                .await
                .unwrap(),
            None
        );
        assert!(matches!(
            store.recover_commit_async(&key, Some(baseline), operation).await,
            Err(SaveError::Conflict { current_revision }) if current_revision == latest
        ));
        let reloaded = store.load_async::<Progress>(&key).await.unwrap();
        assert_eq!(reloaded.revision, latest);
        assert_eq!(reloaded.value, Some(snapshot));
    });
}

#[test]
fn clearing_storage_invalidates_an_indeterminate_write_from_an_observed_empty_slot() {
    let store = Store::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("progress").unwrap();
    let operation = SaveOperationId(1);
    block_on(async {
        let baseline = store
            .load_async::<Progress>(&key)
            .await
            .unwrap()
            .revision
            .unwrap();
        assert_eq!(baseline.revision, 0);
        store
            .backend()
            .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
            .unwrap();
        assert!(matches!(
            store.commit_async(&key, Some(baseline), operation, &Progress { checkpoint: 7 }).await,
            Err(SaveError::Indeterminate { operation_id }) if operation_id == operation
        ));
        store.backend().wipe().unwrap();
        assert_eq!(
            store
                .inspect_operation_async(&key, operation)
                .await
                .unwrap(),
            None
        );
        let cleared = store.load_async::<Progress>(&key).await.unwrap();
        assert!(cleared.value.is_none());
        let current = cleared.revision.unwrap();
        assert_eq!(current.revision, baseline.revision);
        assert_ne!(current.incarnation, baseline.incarnation);
        assert!(matches!(
            store.recover_commit_async(&key, Some(baseline), operation).await,
            Err(SaveError::Conflict { current_revision: Some(revision) }) if revision == current
        ));
    });
}

#[test]
fn slot_names_are_portable() {
    for slot in [
        "",
        ".",
        "../slot",
        r"..\slot",
        "C:slot",
        "slot ",
        "槽",
        "aux",
        "COM9",
        "slot.name",
    ] {
        assert!(matches!(
            SaveSlotKey::new(slot),
            Err(SaveError::InvalidSlot(_))
        ));
    }
    assert!(SaveSlotKey::new("Profile_01-A").is_ok());
    assert!(SaveSlotKey::new(&"a".repeat(246)).is_ok());
    assert!(SaveSlotKey::new(&"a".repeat(247)).is_err());
}

#[test]
fn receipt_recovery_rechecks_if_the_commit_lands_during_load() {
    use std::sync::Mutex;
    struct InFlight {
        backend: MemorySaveBackend,
        pending: Mutex<Option<SaveCommitRequest>>,
    }
    impl SaveBackend for InFlight {
        fn capabilities(&self) -> SaveCapabilities {
            self.backend.capabilities()
        }
        fn load_slot<'a>(
            &'a self,
            key: &'a SaveSlotKey,
        ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
            Box::pin(async move {
                let request = self.pending.lock().unwrap().take();
                if let Some(request) = request {
                    self.backend.commit(request).await?;
                }
                self.backend.load_slot(key).await
            })
        }
        fn commit(
            &self,
            request: SaveCommitRequest,
        ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
            self.backend.commit(request)
        }
        fn inspect_operation<'a>(
            &'a self,
            key: &'a SaveSlotKey,
            operation: SaveOperationId,
        ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
            self.backend.inspect_operation(key, operation)
        }
    }
    let key = SaveSlotKey::new("in-flight").unwrap();
    let operation = SaveOperationId(42);
    let store = SaveStore::with_backend(InFlight {
        backend: MemorySaveBackend::default(),
        pending: Mutex::new(Some(
            SaveCommitRequest::put(key.clone(), None, operation, &Progress { checkpoint: 1 })
                .unwrap(),
        )),
    });
    let receipt = block_on(store.recover_commit_async(&key, None, operation)).unwrap();
    assert_eq!(receipt.operation_id, operation);
    assert_eq!(receipt.revision.revision, 1);
}

#[test]
fn unresolved_recovery_preserves_higher_revision_observed_by_subsequent_load() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[derive(Clone)]
    struct DelayedInspect {
        backend: MemorySaveBackend,
        fail_next_inspect: Arc<AtomicBool>,
    }

    impl SaveBackend for DelayedInspect {
        fn capabilities(&self) -> SaveCapabilities {
            self.backend.capabilities()
        }

        fn load_slot<'a>(
            &'a self,
            key: &'a SaveSlotKey,
        ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
            self.backend.load_slot(key)
        }

        fn commit(
            &self,
            request: SaveCommitRequest,
        ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
            self.backend.commit(request)
        }

        fn inspect_operation<'a>(
            &'a self,
            key: &'a SaveSlotKey,
            operation: SaveOperationId,
        ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
            if self.fail_next_inspect.swap(false, Ordering::Relaxed) {
                return Box::pin(async { Err(SaveError::Aborted) });
            }
            self.backend.inspect_operation(key, operation)
        }
    }

    let inner = MemorySaveBackend::default();
    let wrapped = DelayedInspect {
        backend: inner.clone(),
        fail_next_inspect: Arc::new(AtomicBool::new(false)),
    };
    let store = SaveStore::with_backend(wrapped.clone());
    let external = Store::with_backend(inner.clone());
    let first = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    assert_eq!(first.revision.revision, 1);

    // Rev 2 publishes, but both initial confirmation and immediate recovery fail.
    inner
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    wrapped.fail_next_inspect.store(true, Ordering::Relaxed);
    let err = store.save("slot", &Progress { checkpoint: 2 }).unwrap_err();
    assert!(matches!(err, SaveError::Aborted));

    // Another writer observes rev 2 and publishes rev 3.
    let loaded_ext: Progress = external.load("slot").unwrap();
    assert_eq!(loaded_ext.checkpoint, 2);
    let rev3 = external.save("slot", &Progress { checkpoint: 3 }).unwrap();
    assert_eq!(rev3.revision.revision, 3);

    // Local store loads rev 3, then saves rev 4 without reverting its CAS baseline to rev 2.
    let loaded: Progress = store.load("slot").unwrap();
    assert_eq!(loaded.checkpoint, 3);
    let rev4 = store.save("slot", &Progress { checkpoint: 4 }).unwrap();
    assert_eq!(rev4.revision.revision, 4);
    assert_eq!(store.load::<Progress>("slot").unwrap().checkpoint, 4);
}
