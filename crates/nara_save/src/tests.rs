use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use bevy_ecs::component::Component;
use nara_app::tasks::block_on;
use nara_reflect::{Bytes, Schema};

use super::{
    file::{FilePause, READ_ATTEMPTS},
    memory_tests::{Progress, ProgressV2},
    wire::SaveSchema,
    *,
};

type Store = SaveStore<FileSaveBackend>;

fn slot_path(store: &Store, slot: &str, suffix: &str) -> std::path::PathBuf {
    store
        .backend()
        .path(&SaveSlotKey::new(slot).unwrap(), suffix)
}

#[derive(Component, Schema, Debug)]
#[schema(crate = "nara_reflect", id = "game.OtherSnapshot", version = 1)]
struct OtherSnapshot {
    checkpoint: u16,
}

#[derive(Component, Schema)]
#[schema(crate = "nara_reflect", id = "game.Blob", version = 1)]
struct Blob {
    data: Bytes,
}

#[test]
fn damaged_primary_preserves_the_last_usable_backup() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("portable").join("saves");
    let store = Store::in_dir(&directory);
    let key = SaveSlotKey::new("slot").unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    assert!(
        block_on(store.load_async::<Progress>(&key))
            .unwrap()
            .value
            .is_none()
    );
    assert!(!directory.exists());

    let first = Progress { checkpoint: 1 };
    let first_bytes = Store::encode_snapshot(&first).unwrap();
    store.save("slot", &first).unwrap();
    store.save("slot", &Progress { checkpoint: 2 }).unwrap();
    let mut record = fs::read(&path).unwrap();
    let primary = primary_offset(&record);
    record[primary + wire::HEADER_BYTES] ^= 1;
    fs::write(&path, &record).unwrap();

    assert!(matches!(
        store.load::<Progress>("slot"),
        Err(SaveError::Corrupt { .. })
    ));
    let raw = block_on(store.backend().load_slot(&key)).unwrap().unwrap();
    assert_eq!(raw.recovery_source(), Some(SaveRecoverySource::Backup));
    assert_eq!(raw.backup(), Some(first_bytes.as_slice()));
    let recovered = block_on(store.load_async::<Progress>(&key)).unwrap();
    assert!(recovered.recovered);
    assert_eq!(recovered.value, Some(first));
    assert_eq!(fs::read(&path).unwrap(), record);

    let receipt = store
        .commit(
            &key,
            recovered.revision,
            SaveOperationId(33),
            &Progress { checkpoint: 3 },
        )
        .unwrap();
    let reopened = Store::in_dir(&directory);
    let raw = block_on(reopened.backend().load_slot(&key))
        .unwrap()
        .unwrap();
    assert_eq!(raw.backup(), Some(first_bytes.as_slice()));
    assert_eq!(raw.recovery_source(), Some(SaveRecoverySource::Primary));
    assert_eq!(reopened.load::<Progress>("slot").unwrap().checkpoint, 3);
    assert_eq!(
        block_on(reopened.inspect_operation_async(&key, receipt.operation_id)).unwrap(),
        Some(receipt)
    );
    assert!(!directory.join("slot.nsav.bak").exists());
}

#[test]
fn a_checksum_valid_but_undecodable_snapshot_does_not_rotate() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let first = Progress { checkpoint: 1 };
    let receipt = store.save("slot", &first).unwrap();
    let malformed = wire::encode(SaveSchema::of::<Progress>().unwrap(), &[]).unwrap();
    let corrupt =
        block_on(store.import_async(&key, Some(receipt.revision), SaveOperationId(2), malformed))
            .unwrap();
    assert!(matches!(
        store.load::<Progress>("slot"),
        Err(SaveError::Decode { .. })
    ));
    let recovered = store.load_with_backup::<Progress>("slot").unwrap();
    assert!(recovered.recovered);
    assert_eq!(recovered.revision, Some(corrupt.revision));
    assert_eq!(recovered.value, first);
    store.save("slot", &Progress { checkpoint: 3 }).unwrap();
    let raw = block_on(store.backend().load_slot(&key)).unwrap().unwrap();
    assert_eq!(
        raw.backup(),
        Some(Store::encode_snapshot(&first).unwrap().as_slice())
    );
}

#[test]
fn native_delete_publishes_a_tombstone_and_preserves_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let first = store.save("slot", &Progress { checkpoint: 2 }).unwrap();
    let deleted = store.delete("slot").unwrap();
    let reopened = Store::in_dir(temp.path());
    let raw = block_on(reopened.backend().load_slot(&key))
        .unwrap()
        .unwrap();
    assert!(raw.is_tombstone());
    assert_eq!(raw.revision, deleted.revision);
    assert_eq!(raw.primary(), None);
    assert_eq!(raw.backup(), None);
    assert_eq!(
        block_on(reopened.inspect_operation_async(&key, first.operation_id)).unwrap(),
        Some(first)
    );
    assert!(
        matches!(reopened.save("slot", &Progress { checkpoint: 3 }), Err(SaveError::Conflict { current_revision: Some(current) }) if current == deleted.revision)
    );
    assert!(matches!(
        reopened.load::<Progress>("slot"),
        Err(SaveError::NotFound(_))
    ));
    assert_eq!(
        reopened
            .save("slot", &Progress { checkpoint: 3 })
            .unwrap()
            .revision
            .revision,
        4
    );
}

#[test]
fn migration_receives_the_intact_old_payload_and_no_implicit_write() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let old = Progress { checkpoint: 3 };
    let original = store.save("slot", &old).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        store.load::<ProgressV2>("slot"),
        Err(SaveError::SchemaVersionMismatch {
            expected: 2,
            found: 1
        })
    ));
    block_on(async {
        assert!(matches!(
            store
                .load_with_migration_async::<OtherSnapshot>(&key, |_, _| panic!("same version"))
                .await,
            Err(SaveError::SchemaHashMismatch)
        ));
        let migrated = store
            .load_with_migration_async(&key, |version, payload| {
                assert_eq!(version, 1);
                assert_eq!(payload, old.encode_postcard()?.as_slice());
                Ok(ProgressV2 {
                    checkpoint: Progress::decode_postcard(payload)?.checkpoint,
                    finished: false,
                })
            })
            .await
            .unwrap();
        assert_eq!(migrated.revision, Some(original.revision));
        assert_eq!(fs::read(path).unwrap(), before);
        let value = migrated.value.unwrap();
        assert_eq!(
            value,
            ProgressV2 {
                checkpoint: 3,
                finished: false
            }
        );
        store
            .commit_async(&key, migrated.revision, SaveOperationId(3), &value)
            .await
            .unwrap();
        assert_eq!(
            store
                .load_with_migration_async::<ProgressV2>(&key, |_, _| panic!("current version"))
                .await
                .unwrap()
                .value,
            Some(value)
        );
        assert!(matches!(
            store.load_async::<Progress>(&key).await,
            Err(SaveError::SchemaVersionMismatch {
                expected: 1,
                found: 2
            })
        ));
    });
}

fn upgrade_progress(old: Progress) -> Result<ProgressV2, SaveError> {
    Ok(ProgressV2 {
        checkpoint: old.checkpoint,
        finished: false,
    })
}

#[test]
fn first_schema_upgrade_preserves_the_verified_primary_or_backup() {
    for damage_primary in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::in_dir(temp.path());
        let key = SaveSlotKey::new("slot").unwrap();
        let file = slot_path(&store, "slot", ".slot.nsav");
        let old = Progress { checkpoint: 11 };
        let saved = Store::encode_snapshot(&old).unwrap();
        let first = store.save("slot", &old).unwrap();
        let baseline = if damage_primary {
            let receipt = store.save("slot", &Progress { checkpoint: 12 }).unwrap();
            damage_primary_payload(&file);
            receipt.revision
        } else {
            first.revision
        };
        block_on(async {
            let before = fs::read(&file).unwrap();
            let loaded = store
                .load_with_typed_migration_async(&key, upgrade_progress)
                .await
                .unwrap();
            assert_eq!(loaded.revision, Some(baseline));
            assert_eq!(loaded.recovered, damage_primary);
            assert_eq!(loaded.value.as_ref().unwrap().checkpoint, 11);
            let compatible = store
                .load_with_migration_async(&key, |version, payload| {
                    assert_eq!(version, 1);
                    upgrade_progress(Progress::decode_postcard(payload)?)
                })
                .await
                .unwrap();
            assert_eq!(compatible.recovered, damage_primary);
            assert_eq!(compatible.value, loaded.value);
            assert_eq!(fs::read(&file).unwrap(), before);

            let upgraded = store
                .commit_migration_async(&key, SaveOperationId(3), upgrade_progress)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(upgraded.revision.revision, baseline.revision + 1);
            let raw = store.backend().load_slot(&key).await.unwrap().unwrap();
            assert_eq!(raw.backup(), Some(saved.as_slice()));
            let current = raw.decode::<ProgressV2>().unwrap();
            assert_eq!(current.value, loaded.value);
            assert!(!current.recovered);
            assert_eq!(
                store
                    .commit_migration_async::<ProgressV2, Progress>(
                        &key,
                        SaveOperationId(4),
                        |_| { panic!("already upgraded") }
                    )
                    .await
                    .unwrap(),
                None
            );
            assert!(matches!(
                store
                    .load_with_migration_async::<Progress>(&key, |_, _| panic!("future schema"))
                    .await,
                Err(SaveError::SchemaVersionMismatch {
                    expected: 1,
                    found: 2
                })
            ));
            assert!(matches!(
                store
                    .commit_migration_async::<Progress, Progress>(
                        &key,
                        SaveOperationId(4),
                        |_| panic!("future schema")
                    )
                    .await,
                Err(SaveError::SchemaVersionMismatch {
                    expected: 1,
                    found: 2
                })
            ));

            damage_primary_payload(&file);
            let recovered = store
                .load_with_typed_migration_async(&key, upgrade_progress)
                .await
                .unwrap();
            assert!(recovered.recovered);
            assert_eq!(recovered.value, loaded.value);
            assert_eq!(recovered.revision, Some(upgraded.revision));
        });
    }
}

#[test]
fn typed_migration_rejects_a_different_old_schema_hash_before_conversion() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 3 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let before = fs::read(&path).unwrap();
    block_on(async {
        assert!(matches!(
            store
                .load_with_typed_migration_async::<ProgressV2, OtherSnapshot>(&key, |_| panic!(
                    "wrong hash"
                ))
                .await,
            Err(SaveError::SchemaHashMismatch)
        ));
        assert!(matches!(
            store
                .commit_migration_async::<ProgressV2, OtherSnapshot>(
                    &key,
                    SaveOperationId(2),
                    |_| panic!("wrong hash")
                )
                .await,
            Err(SaveError::SchemaHashMismatch)
        ));
    });
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn typed_migration_conflicts_on_a_changed_revision_or_source_replica() {
    for change_revision in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::in_dir(temp.path());
        let key = SaveSlotKey::new("slot").unwrap();
        let path = slot_path(&store, "slot", ".slot.nsav");
        let first = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
        let mut current = first.revision;
        let attempt = SaveOperationId(3);
        let result = block_on(store.commit_migration_async(&key, attempt, |old| {
            if change_revision {
                current = store
                    .backend()
                    .commit_blocking(SaveCommitRequest::put(
                        key.clone(),
                        Some(first.revision),
                        SaveOperationId(2),
                        &Progress { checkpoint: 2 },
                    )?)?
                    .revision;
            } else {
                damage_primary_payload(&path);
            }
            upgrade_progress(old)
        }));
        assert!(matches!(
            result, Err(SaveError::Conflict { current_revision: Some(latest) }) if latest == current
        ));
        assert_eq!(
            block_on(store.inspect_operation_async(&key, attempt)).unwrap(),
            None
        );
        if change_revision {
            assert_eq!(store.load::<Progress>("slot").unwrap().checkpoint, 2);
        } else {
            assert!(matches!(
                store.load::<Progress>("slot"),
                Err(SaveError::Corrupt { .. })
            ));
        }
    }
}

#[test]
fn rejects_header_damage_before_migration_and_never_resets_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let mut bytes = fs::read(&path).unwrap();
    let primary = primary_offset(&bytes);
    bytes[primary + 6] = 3;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        block_on(
            store.load_with_migration_async::<ProgressV2>(&key, |_, _| panic!("invalid digest"))
        ),
        Err(SaveError::Corrupt { .. })
    ));

    bytes[primary + 4] = 2;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        store.load::<Progress>("slot"),
        Err(SaveError::UnsupportedFormatVersion(2))
    ));

    bytes[8] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        store.save("slot", &Progress { checkpoint: 4 }),
        Err(SaveError::Corrupt { .. })
    ));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn unknown_wire_version_blocks_backup_load_export_and_legacy_import() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let value = Progress { checkpoint: 4 };
    store.save("slot", &value).unwrap();
    store.save("slot", &value).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let primary = primary_offset(&bytes);
    bytes[primary + 4..primary + 6].copy_from_slice(&9_u16.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        store.load_with_backup::<Progress>("slot"),
        Err(SaveError::UnsupportedFormatVersion(9))
    ));
    assert!(matches!(
        block_on(
            store.load_with_migration_async::<ProgressV2>(&key, |_, _| panic!("future format"))
        ),
        Err(SaveError::UnsupportedFormatVersion(9))
    ));
    assert!(matches!(
        block_on(store.export_async(&key)),
        Err(SaveError::UnsupportedFormatVersion(9))
    ));

    let legacy = SaveSlotKey::new("legacy").unwrap();
    fs::write(temp.path().join("legacy.nsav"), b"NSAV\x09\0").unwrap();
    fs::write(
        temp.path().join("legacy.nsav.bak"),
        Store::encode_snapshot(&value).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.backend().import_legacy(&legacy, SaveOperationId(3)),
        Err(SaveError::UnsupportedFormatVersion(9))
    ));
    assert!(!slot_path(&store, "legacy", ".slot.nsav").exists());
}

#[test]
fn caps_snapshot_size_before_touching_storage_and_bounds_container_reads() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("saves");
    let store = Store::in_dir(&directory);
    let key = SaveSlotKey::new("slot").unwrap();
    let value = Blob {
        data: vec![0; MAX_SAVE_BYTES - wire::HEADER_BYTES].into(),
    };
    assert!(matches!(
        store.save("slot", &value),
        Err(SaveError::PayloadTooLarge(_))
    ));
    assert!(matches!(
        block_on(store.import_async(&key, None, SaveOperationId(1), vec![0; MAX_SAVE_BYTES + 1])),
        Err(SaveError::PayloadTooLarge(_))
    ));
    assert!(!directory.exists());

    fs::create_dir(&directory).unwrap();
    fs::File::create(slot_path(&store, "slot", ".slot.nsav"))
        .unwrap()
        .set_len(SaveSlotRecord::MAX_ENCODED_BYTES as u64 + 1)
        .unwrap();
    assert!(matches!(
        store.load::<Blob>("slot"),
        Err(SaveError::Corrupt { .. })
    ));
}

#[test]
fn legacy_pair_import_is_explicit_and_preserves_originals_on_failure() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let primary = Store::encode_snapshot(&Progress { checkpoint: 2 }).unwrap();
    let backup = Store::encode_snapshot(&Progress { checkpoint: 1 }).unwrap();
    let legacy_primary = temp.path().join("slot.sav");
    let legacy_backup = temp.path().join("slot.sav.bak");
    fs::write(&legacy_primary, &primary).unwrap();
    fs::write(&legacy_backup, &backup).unwrap();
    assert!(matches!(
        store.load::<Progress>("slot"),
        Err(SaveError::NotFound(_))
    ));

    fs::create_dir(&path).unwrap();
    let operation = SaveOperationId(1);
    assert!(
        matches!(store.backend().import_legacy(&key, operation), Err(SaveError::UnsafePath(entry)) if entry == path)
    );
    assert_eq!(fs::read(&legacy_primary).unwrap(), primary);
    assert_eq!(fs::read(&legacy_backup).unwrap(), backup);
    fs::remove_dir(&path).unwrap();

    let receipt = store
        .backend()
        .import_legacy(&key, operation)
        .unwrap()
        .unwrap();
    let loaded = block_on(store.backend().load_slot(&key)).unwrap().unwrap();
    assert_eq!(loaded.primary(), Some(primary.as_slice()));
    assert_eq!(loaded.backup(), Some(backup.as_slice()));
    assert_eq!(
        block_on(store.inspect_operation_async(&key, operation)).unwrap(),
        Some(receipt)
    );
    assert!(
        matches!(store.backend().import_legacy(&key, SaveOperationId(2)), Err(SaveError::Conflict { current_revision: Some(current) }) if current == receipt.revision)
    );
    assert_eq!(fs::read(legacy_primary).unwrap(), primary);
    assert_eq!(fs::read(legacy_backup).unwrap(), backup);
}

#[test]
fn corrupt_magic_or_truncated_legacy_primary_recovers_without_overwriting_sources() {
    for damaged in [b"BAD!".as_slice(), b"NSAV".as_slice()] {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::in_dir(temp.path());
        let key = SaveSlotKey::new("slot").unwrap();
        let primary_path = temp.path().join("slot.nsav");
        let backup_path = temp.path().join("slot.nsav.bak");
        fs::write(&primary_path, damaged).unwrap();
        assert!(matches!(
            store.load::<Progress>("slot"),
            Err(SaveError::LegacyImportRequired(_))
        ));
        assert!(matches!(
            store.save("slot", &Progress { checkpoint: 3 }),
            Err(SaveError::LegacyImportRequired(_))
        ));
        assert!(matches!(
            store.backend().import_legacy(&key, SaveOperationId(1)),
            Err(SaveError::Corrupt { .. })
        ));
        assert_eq!(fs::read(&primary_path).unwrap(), damaged);
        let backup = Store::encode_snapshot(&Progress { checkpoint: 1 }).unwrap();
        fs::write(&backup_path, &backup).unwrap();
        store
            .backend()
            .import_legacy(&key, SaveOperationId(2))
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(backup_path).unwrap(), backup);
        assert_eq!(fs::read(primary_path).unwrap(), damaged);
        assert_eq!(store.load::<Progress>("slot").unwrap().checkpoint, 1);
    }
}

#[test]
fn truncated_backup_preserves_primary_metadata_and_can_be_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let receipt = store.save("slot", &Progress { checkpoint: 2 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let mut bytes = fs::read(&path).unwrap();
    bytes.pop();
    fs::write(&path, bytes).unwrap();

    let loaded = block_on(store.load_async::<Progress>(&key)).unwrap();
    assert_eq!(loaded.value.unwrap().checkpoint, 2);
    assert_eq!(loaded.revision, Some(receipt.revision));
    assert!(!loaded.recovered);
    assert_eq!(
        block_on(store.inspect_operation_async(&key, receipt.operation_id)).unwrap(),
        Some(receipt)
    );
    store.save("slot", &Progress { checkpoint: 3 }).unwrap();
    let raw = block_on(store.backend().load_slot(&key)).unwrap().unwrap();
    assert_eq!(
        raw.backup(),
        Some(
            Store::encode_snapshot(&Progress { checkpoint: 2 })
                .unwrap()
                .as_slice()
        )
    );
}

#[test]
fn case_distinct_slots_have_independent_containers_locks_and_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    for suffix in [".slot.nsav", ".slot.lock"] {
        assert_ne!(
            slot_path(&store, "profile", suffix),
            slot_path(&store, "PROFILE", suffix)
        );
    }
    for (slot, checkpoint) in [("profile", 1), ("PROFILE", 2)] {
        let receipt = store.save(slot, &Progress { checkpoint }).unwrap();
        assert_eq!(receipt.revision.revision, 1);
        let hash = blake3::hash(slot.as_bytes());
        assert!(temp.path().join(format!("{hash}.slot.nsav")).is_file());
        assert!(temp.path().join(format!("{hash}.slot.lock")).is_file());
    }
    assert_eq!(store.load::<Progress>("profile").unwrap().checkpoint, 1);
    assert_eq!(store.load::<Progress>("PROFILE").unwrap().checkpoint, 2);
}

#[cfg(unix)]
#[test]
fn missing_ancestors_are_synced_before_the_first_strict_commit() {
    use std::sync::{Arc, atomic::AtomicUsize};

    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap().join("data");
    let mut backend = FileSaveBackend::in_dir(parent.join("app/saves"));
    backend.sync_fault = Some(super::file::SyncFault {
        path: parent.clone(),
        remaining: Arc::new(AtomicUsize::new(1)),
    });
    let store = SaveStore::with_backend(backend);
    assert!(
        matches!(store.save("slot", &Progress { checkpoint: 1 }), Err(SaveError::Io { path, .. }) if path == parent)
    );
    assert!(!slot_path(&store, "slot", ".slot.nsav").exists());
    assert_eq!(
        store
            .save("slot", &Progress { checkpoint: 1 })
            .unwrap()
            .durability,
        SaveDurability::Strict
    );
}

#[cfg(unix)]
#[test]
fn concurrent_creator_flushes_visible_ancestors_before_strict_acknowledgement() {
    use std::sync::{Arc, atomic::AtomicUsize};

    let temp = tempfile::tempdir().unwrap();
    let ancestor = temp.path().canonicalize().unwrap().join("data");
    let directory = ancestor.join("app/saves");
    let pause = FilePause::new(directory.clone(), 1);
    let mut creator = FileSaveBackend::in_dir(&directory);
    creator.create_pause = Some(pause.clone());
    let mut concurrent = FileSaveBackend::in_dir(&directory);
    concurrent.sync_fault = Some(super::file::SyncFault {
        path: ancestor.clone(),
        remaining: Arc::new(AtomicUsize::new(1)),
    });
    let first = SaveCommitRequest::put(
        SaveSlotKey::new("first").unwrap(),
        None,
        SaveOperationId(1),
        &Progress { checkpoint: 1 },
    )
    .unwrap();
    let second_key = SaveSlotKey::new("second").unwrap();
    let second = SaveCommitRequest::put(
        second_key.clone(),
        None,
        SaveOperationId(2),
        &Progress { checkpoint: 2 },
    )
    .unwrap();
    let (first, failed, published_before_sync, retry) = thread::scope(|scope| {
        let first = scope.spawn(|| creator.commit_blocking(first));
        pause.wait_until_paused();
        let failed = concurrent.commit_blocking(second.clone());
        let published_before_sync = concurrent.path(&second_key, ".slot.nsav").exists();
        let retry = concurrent.commit_blocking(second);
        pause.resume();
        (first.join().unwrap(), failed, published_before_sync, retry)
    });
    assert!(matches!(failed, Err(SaveError::Io { path, .. }) if path == ancestor));
    assert!(!published_before_sync);
    assert_eq!(retry.unwrap().durability, SaveDurability::Strict);
    assert_eq!(first.unwrap().durability, SaveDurability::Strict);
}

#[cfg(unix)]
#[test]
fn lost_strict_import_receipt_requires_successful_sync_under_slot_lock() {
    use std::sync::{Arc, atomic::AtomicUsize};

    let temp = tempfile::tempdir().unwrap();
    let mut backend = FileSaveBackend::in_dir(temp.path());
    backend.sync_fault = Some(super::file::SyncFault {
        path: temp.path().to_owned(),
        remaining: Arc::new(AtomicUsize::new(2)),
    });
    let store = SaveStore::with_backend(backend);
    let primary = temp.path().join("slot.nsav");
    let backup = temp.path().join("slot.nsav.bak");
    let bytes = Store::encode_snapshot(&Progress { checkpoint: 1 }).unwrap();
    fs::write(&primary, b"NSAV").unwrap();
    fs::write(&backup, &bytes).unwrap();
    let key = SaveSlotKey::new("slot").unwrap();
    let operation = SaveOperationId(42);
    assert!(
        matches!(store.backend().import_legacy(&key, operation), Err(SaveError::Indeterminate { operation_id }) if operation_id == operation)
    );
    assert!(
        matches!(block_on(store.recover_commit_async(&key, None, operation)), Err(SaveError::Indeterminate { operation_id }) if operation_id == operation)
    );
    let receipt = block_on(store.recover_commit_async(&key, None, operation)).unwrap();
    assert_eq!(receipt.operation_id, operation);
    assert_eq!(receipt.durability, SaveDurability::Strict);
    assert_eq!(receipt.revision.revision, 1);
    assert_eq!(fs::read(primary).unwrap(), b"NSAV");
    assert_eq!(fs::read(backup).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn blocking_write_recovers_its_pending_receipt_before_next_commit() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let temp = tempfile::tempdir().unwrap();
    let remaining = Arc::new(AtomicUsize::new(0));
    let mut backend = FileSaveBackend::in_dir(temp.path());
    backend.sync_fault = Some(super::file::SyncFault {
        path: temp.path().to_owned(),
        remaining: remaining.clone(),
    });
    let store = Store::with_backend(backend);
    let first = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let key = SaveSlotKey::new("slot").unwrap();
    remaining.store(2, Ordering::Relaxed);
    let Err(SaveError::Indeterminate { operation_id }) =
        store.save("slot", &Progress { checkpoint: 2 })
    else {
        panic!(
            "publication and receipt confirmation must both encounter the injected sync failure"
        );
    };
    let visible = block_on(store.load_async::<Progress>(&key)).unwrap();
    assert_eq!(visible.value.unwrap().checkpoint, 2);
    assert_eq!(
        visible.revision.unwrap().revision,
        first.revision.revision + 1
    );

    let next = store.save("slot", &Progress { checkpoint: 3 }).unwrap();
    let lost = block_on(store.inspect_operation_async(&key, operation_id))
        .unwrap()
        .unwrap();
    assert_eq!(Some(lost.revision), visible.revision);
    assert_eq!(lost.durability, SaveDurability::Strict);
    assert_eq!(next.revision.revision, lost.revision.revision + 1);
    assert_ne!(next.operation_id, operation_id);
    assert_eq!(store.load::<Progress>("slot").unwrap().checkpoint, 3);
}

#[test]
fn reader_reopens_a_regular_file_replaced_during_identity_check() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let first = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let request = SaveCommitRequest::put(
        key.clone(),
        Some(first.revision),
        SaveOperationId(2),
        &Progress { checkpoint: 2 },
    )
    .unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let (second, loaded) =
        read_during_replacement(&store, &key, || replace_open_slot(&store, &path, request));
    let second = second.unwrap();
    let loaded = loaded.unwrap();
    assert_eq!(loaded.revision, Some(second.revision));
    assert_eq!(loaded.value, Some(Progress { checkpoint: 2 }));
    assert!(!loaded.recovered);
}

#[cfg(unix)]
fn replace_open_slot(
    store: &Store,
    _path: &Path,
    request: SaveCommitRequest,
) -> Result<SaveCommitReceipt, SaveError> {
    store.backend().commit_blocking(request)
}

#[cfg(windows)]
fn replace_open_slot(
    store: &Store,
    path: &Path,
    request: SaveCommitRequest,
) -> Result<SaveCommitReceipt, SaveError> {
    let staging = path.with_extension("staging");
    let old = path.with_extension(format!("old-{}", request.operation_id.0));
    let bytes = fs::read(path).unwrap();
    let mut record = Some(SaveSlotRecord::decode(&bytes, request.key.location())?);
    let receipt = SaveSlotRecord::apply(
        &mut record,
        0,
        request.prepare()?,
        store.backend().capabilities().durability,
    )?;
    fs::write(&staging, record.unwrap().encode()).unwrap();
    fs::rename(path, old).unwrap();
    fs::rename(staging, path).unwrap();
    Ok(receipt)
}

#[test]
fn reader_stops_after_bounded_regular_replacements() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let first = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let pause = FilePause::new(path.clone(), READ_ATTEMPTS);
    let mut reader = store.backend().clone();
    reader.read_pause = Some(pause.clone());
    let reader = Store::with_backend(reader);
    let error = thread::scope(|scope| {
        let load = scope.spawn(|| block_on(reader.load_async::<Progress>(&key)));
        let mut revision = first.revision;
        for attempt in 0..READ_ATTEMPTS {
            let request = SaveCommitRequest::put(
                key.clone(),
                Some(revision),
                SaveOperationId((attempt as u128) + 2),
                &Progress { checkpoint: 2 },
            )
            .unwrap();
            pause.wait_until_paused();
            let replacement = replace_open_slot(&store, &path, request);
            pause.resume();
            revision = replacement.unwrap().revision;
        }
        load.join().unwrap().unwrap_err()
    });
    assert!(matches!(
        error, SaveError::Io { path: actual, source }
            if actual == path && source.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn reader_rejects_a_non_file_installed_after_open() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let (replaced, loaded) = read_during_replacement(&store, &key, || {
        fs::rename(&path, temp.path().join("previous.nsav"))?;
        fs::create_dir(&path)
    });
    replaced.unwrap();
    assert!(matches!(loaded, Err(SaveError::UnsafePath(actual)) if actual == path));
}

#[cfg(unix)]
#[test]
fn reader_rejects_a_symlink_installed_after_open() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let (replaced, loaded) = read_during_replacement(&store, &key, || {
        let previous = temp.path().join("previous.nsav");
        fs::rename(&path, &previous)?;
        std::os::unix::fs::symlink(previous, &path)
    });
    replaced.unwrap();
    assert!(matches!(loaded, Err(SaveError::UnsafePath(actual)) if actual == path));
}

fn read_during_replacement<R>(
    store: &Store,
    key: &SaveSlotKey,
    replace: impl FnOnce() -> R,
) -> (R, Result<LoadedSave<Option<Progress>>, SaveError>) {
    let pause = FilePause::new(store.backend().path(key, ".slot.nsav"), 1);
    let mut reader = store.backend().clone();
    reader.read_pause = Some(pause.clone());
    let reader = Store::with_backend(reader);
    thread::scope(|scope| {
        let read = scope.spawn(|| block_on(reader.load_async::<Progress>(key)));
        pause.wait_until_paused();
        let replaced = replace();
        pause.resume();
        (replaced, read.join().unwrap())
    })
}

#[test]
fn rejects_nonportable_application_ids_and_unsafe_entries() {
    for id in [
        "", ".", "..", "../slot", r"..\slot", "C:slot", "slot ", "slot.", "槽", "AuX", "cOm9",
        "LPT1", "NUL.txt",
    ] {
        assert!(matches!(
            Store::for_app(id),
            Err(SaveError::InvalidAppId(_))
        ));
    }
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let path = slot_path(&store, "slot", ".slot.nsav");
    fs::create_dir(&path).unwrap();
    assert!(
        matches!(store.load::<Progress>("slot"), Err(SaveError::UnsafePath(entry)) if entry == path)
    );
    assert!(
        matches!(store.save("slot", &Progress { checkpoint: 1 }), Err(SaveError::UnsafePath(entry)) if entry == path)
    );
    let lock = slot_path(&store, "other", ".slot.lock");
    fs::create_dir(&lock).unwrap();
    assert!(
        matches!(store.save("other", &Progress { checkpoint: 1 }), Err(SaveError::UnsafePath(entry)) if entry == lock)
    );
}

#[test]
fn rejects_links_at_slot_lock_and_managed_directories() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as link_dir, symlink as link_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir as link_dir, symlink_file as link_file};

    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let value = Progress { checkpoint: 1 };
    store.save("target", &value).unwrap();
    let target = slot_path(&store, "target", ".slot.nsav");
    let primary = slot_path(&store, "slot", ".slot.nsav");
    if let Err(error) = link_file(&target, &primary) {
        #[cfg(windows)]
        if error.raw_os_error() == Some(1314) {
            return;
        }
        panic!("could not create test symlink: {error}");
    }
    assert!(
        matches!(store.load::<Progress>("slot"), Err(SaveError::UnsafePath(path)) if path == primary)
    );
    assert!(
        matches!(store.save("slot", &value), Err(SaveError::UnsafePath(path)) if path == primary)
    );
    assert_eq!(store.load::<Progress>("target").unwrap(), value);

    let lock = slot_path(&store, "other", ".slot.lock");
    link_file(temp.path().join("missing.lock"), &lock).unwrap();
    assert!(
        matches!(store.save("other", &value), Err(SaveError::UnsafePath(path)) if path == lock)
    );
    let real_dir = temp.path().join("real-dir");
    fs::create_dir(&real_dir).unwrap();
    let link = temp.path().join("linked-dir");
    link_dir(&real_dir, &link).unwrap();
    assert!(
        matches!(Store::in_dir(link.join("")).save("slot", &value), Err(SaveError::UnsafePath(path)) if path == link)
    );
    let mut backend = FileSaveBackend::in_dir(link.join("saves"));
    backend.app_directory = Some(link.clone());
    assert!(
        matches!(SaveStore::with_backend(backend).save("slot", &value), Err(SaveError::UnsafePath(path)) if path == link)
    );
    assert!(!real_dir.join("saves").exists());
}

const ROUNDS: u16 = 12;
const WORKER_DIR: &str = "NARA_SAVE_CAS_WORKER_DIR";
const WORKER_ID: &str = "NARA_SAVE_CAS_WORKER_ID";

#[test]
fn cross_process_file_lock_serializes_cas() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let first = store.save("race", &Progress { checkpoint: 0 }).unwrap();
    let executable = env::current_exe().unwrap();
    let (_, test_module) = module_path!().split_once("::").unwrap();
    let worker_test = format!("{test_module}::{}", stringify!(file_lock_worker));
    let mut workers: Vec<_> = (1..=2)
        .map(|identity| {
            Command::new(&executable)
                .args(["--exact", &worker_test])
                .env(WORKER_DIR, temp.path())
                .env(WORKER_ID, identity.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();

    for round in 1..=ROUNDS {
        for identity in 1..=2 {
            wait_for(&temp.path().join(format!("ready-{round}-{identity}")));
        }
        fs::write(temp.path().join(format!("start-{round}")), []).unwrap();
        let results: Vec<_> = (1..=2)
            .map(|identity| {
                let result = temp.path().join(format!("result-{round}-{identity}"));
                wait_for(&result);
                fs::read_to_string(result).unwrap()
            })
            .collect();
        let winner = results
            .iter()
            .filter_map(|result| result.strip_prefix("win:"))
            .collect::<Vec<_>>();
        let loser = results
            .iter()
            .filter_map(|result| result.strip_prefix("conflict:"))
            .collect::<Vec<_>>();
        assert_eq!(winner, vec![(u64::from(round) + 1).to_string().as_str()]);
        assert_eq!(loser, winner);
    }
    for worker in workers.drain(..) {
        let output = worker.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let key = SaveSlotKey::new("race").unwrap();
    let final_slot = block_on(store.load_async::<Progress>(&key)).unwrap();
    assert_eq!(
        final_slot.revision,
        Some(SaveRevision {
            incarnation: first.revision.incarnation,
            revision: u64::from(ROUNDS) + 1
        })
    );
}

#[test]
fn file_lock_worker() {
    let Some(directory) = env::var_os(WORKER_DIR) else {
        return;
    };
    let directory = Path::new(&directory);
    let identity: u16 = env::var(WORKER_ID).unwrap().parse().unwrap();
    let store = Store::in_dir(directory);
    let key = SaveSlotKey::new("race").unwrap();
    for round in 1..=ROUNDS {
        let snapshot = block_on(store.load_async::<Progress>(&key)).unwrap();
        assert_eq!(snapshot.revision.unwrap().revision, u64::from(round));
        fs::write(directory.join(format!("ready-{round}-{identity}")), []).unwrap();
        wait_for(&directory.join(format!("start-{round}")));
        let attempt = u128::from(round) * 2 + u128::from(identity);
        let result = match store.commit(
            &key,
            snapshot.revision,
            SaveOperationId(attempt),
            &Progress { checkpoint: round },
        ) {
            Ok(receipt) => format!("win:{}", receipt.revision.revision),
            Err(SaveError::Conflict {
                current_revision: Some(current),
            }) => format!("conflict:{}", current.revision),
            unexpected => panic!("unexpected commit result: {unexpected:?}"),
        };
        let completed = directory.join(format!("result-{round}-{identity}"));
        let staging = completed.with_extension("tmp");
        fs::write(&staging, result).unwrap();
        fs::rename(staging, completed).unwrap();
        if round < ROUNDS {
            for other in 1..=2 {
                wait_for(&directory.join(format!("result-{round}-{other}")));
            }
        }
    }
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "worker did not publish {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn damage_primary_payload(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let offset = primary_offset(&bytes) + wire::HEADER_BYTES;
    bytes[offset] ^= 1;
    fs::write(path, bytes).unwrap();
}

fn primary_offset(container: &[u8]) -> usize {
    64 + usize::from(container[7]) * 25
}

#[cfg(unix)]
#[test]
fn ancestor_sync_does_not_open_directories_above_storage_root() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let temp = tempfile::tempdir().unwrap();
    let above = temp.path().canonicalize().unwrap();
    let root = above.join("storage");
    fs::create_dir(&root).unwrap();
    let calls = Arc::new(AtomicUsize::new(1));
    let mut backend = FileSaveBackend::in_dir(root.join("app/saves"));
    backend.sync_fault = Some(super::file::SyncFault {
        path: above,
        remaining: calls.clone(),
    });
    let receipt = SaveStore::with_backend(backend)
        .save("slot", &Progress { checkpoint: 1 })
        .unwrap();
    assert_eq!(receipt.durability, SaveDurability::Strict);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn oversized_future_legacy_primary_does_not_roll_back_to_backup() {
    let temp = tempfile::tempdir().unwrap();
    let primary = temp.path().join("slot.nsav");
    fs::write(&primary, b"NSAV\x09\0").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(primary)
        .unwrap()
        .set_len(MAX_SAVE_BYTES as u64 + 1)
        .unwrap();
    fs::write(
        temp.path().join("slot.nsav.bak"),
        Store::encode_snapshot(&Progress { checkpoint: 1 }).unwrap(),
    )
    .unwrap();
    let store = Store::in_dir(temp.path());
    assert!(matches!(
        store
            .backend()
            .import_legacy(&SaveSlotKey::new("slot").unwrap(), SaveOperationId(12)),
        Err(SaveError::UnsupportedFormatVersion(9))
    ));
}

#[test]
fn stale_backup_migration_cannot_replace_a_restored_primary() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let latest = store.save("slot", &Progress { checkpoint: 2 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let restored = fs::read(&path).unwrap();
    damage_primary_payload(&path);
    let result =
        block_on(
            store.commit_migration_async(&key, SaveOperationId(42), |old: Progress| {
                assert_eq!(old.checkpoint, 1);
                fs::write(&path, &restored).unwrap();
                upgrade_progress(old)
            }),
        );
    assert!(
        matches!(result, Err(SaveError::Conflict { current_revision: Some(current) }) if current == latest.revision)
    );
    assert_eq!(fs::read(&path).unwrap(), restored);
}
