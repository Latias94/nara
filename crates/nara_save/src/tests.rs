use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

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

#[derive(Schema, Debug)]
#[schema(crate = "nara_reflect", id = "game.OtherSnapshot", version = 1)]
struct OtherSnapshot {
    checkpoint: u16,
}

#[derive(Schema)]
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
    assert_eq!(raw.recovery_source(), Some(SaveRecoverySource::Backup(1)));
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
    assert_eq!(
        fs::read(slot_path(&store, "slot", ".slot.nsav.bak1")).unwrap(),
        first_bytes
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
}

#[test]
fn a_checksum_valid_but_undecodable_snapshot_does_not_rotate() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let first = Progress { checkpoint: 1 };
    let receipt = store.save("slot", &first).unwrap();
    let malformed = wire::encode(
        SaveSchema::of::<Progress>().unwrap(),
        &[],
        Default::default(),
    )
    .unwrap();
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
fn future_flags_block_recovery_and_overwrite_even_with_a_valid_backup() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    store.save("slot", &Progress { checkpoint: 2 }).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let start = primary_offset(&bytes);
    let end = start
        + Store::encode_snapshot(&Progress { checkpoint: 2 })
            .unwrap()
            .len();
    assert!(bytes[end..].starts_with(b"NSAV"));
    bytes[start + 8] = 1;
    let mut hash = blake3::Hasher::new();
    hash.update(&bytes[start..start + 32]);
    hash.update(&bytes[start + 64..end]);
    bytes[start + 32..start + 64].copy_from_slice(hash.finalize().as_bytes());
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        store.load_with_backup::<Progress>("slot"),
        Err(SaveError::UnsupportedFlags { flags: 1 })
    ));
    assert!(matches!(
        block_on(store.load_with_typed_migration_async(&key, upgrade_progress)),
        Err(SaveError::UnsupportedFlags { flags: 1 })
    ));
    assert!(matches!(
        block_on(store.export_async(&key)),
        Err(SaveError::UnsupportedFlags { flags: 1 })
    ));
    assert!(matches!(
        store.save("slot", &Progress { checkpoint: 3 }),
        Err(SaveError::UnsupportedFlags { flags: 1 })
    ));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn same_version_migration_requires_the_exact_historical_hash() {
    #[derive(Schema, Debug, PartialEq)]
    #[schema(crate = "nara_reflect", id = "game.Progress", version = 1)]
    struct Revised {
        checkpoint: u16,
        gems: u32,
    }
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 7 }).unwrap();
    let original = block_on(store.export_async(&key)).unwrap();
    assert!(matches!(
        store.load::<Revised>("slot"),
        Err(SaveError::SchemaHashMismatch)
    ));
    let convert = |old: Progress| {
        Ok(Revised {
            checkpoint: old.checkpoint,
            gems: 0,
        })
    };
    store.register_same_version_migration(convert).unwrap();
    assert!(store.register_same_version_migration(convert).is_err());
    let value = store.load::<Revised>("slot").unwrap();
    assert_eq!(
        value,
        Revised {
            checkpoint: 7,
            gems: 0
        }
    );
    let loaded = block_on(store.load_async::<Revised>(&key)).unwrap();
    assert!(!loaded.recovered);
    assert_eq!(loaded.value, Some(value));
    let registered = block_on(store.load_with_migration_async::<Revised>(&key, |_, _| {
        panic!("same-version data must never reach the raw version hook")
    }))
    .unwrap();
    assert_eq!(registered.value, loaded.value);
    assert_eq!(block_on(store.export_async(&key)).unwrap(), original);
    block_on(store.commit_migration_async(&key, SaveOperationId(10), convert))
        .unwrap()
        .unwrap();
    assert_eq!(
        Store::in_dir(temp.path())
            .load::<Revised>("slot")
            .unwrap()
            .checkpoint,
        7
    );
    store
        .save("other", &OtherSnapshot { checkpoint: 1 })
        .unwrap();
    assert!(matches!(
        store.load::<Revised>("other"),
        Err(SaveError::SchemaHashMismatch)
    ));
}

#[test]
fn typed_migration_chain_commits_each_generation() {
    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "game.Progress", version = 3)]
    struct ProgressV3 {
        checkpoint: u16,
        finished: bool,
        gems: u32,
    }
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 5 }).unwrap();
    block_on(store.commit_migration_async(&key, SaveOperationId(11), upgrade_progress))
        .unwrap()
        .unwrap();
    let receipt =
        block_on(
            store.commit_migration_async(&key, SaveOperationId(12), |v2: ProgressV2| {
                Ok(ProgressV3 {
                    checkpoint: v2.checkpoint,
                    finished: v2.finished,
                    gems: 9,
                })
            }),
        )
        .unwrap()
        .unwrap();
    assert_eq!(receipt.revision.revision, 3);
    let latest = store.load::<ProgressV3>("slot").unwrap();
    assert_eq!((latest.checkpoint, latest.gems), (5, 9));
}

#[test]
fn unknown_wire_version_blocks_backup_load_migration_and_export() {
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
}

#[test]
fn commercial_snapshot_round_trips_through_file_and_async_store() {
    #[derive(Schema, PartialEq)]
    #[schema(crate = "nara_reflect", id = "test.City", version = 1)]
    struct City {
        residents: Vec<u32>,
        tiles: Bytes,
    }
    let city = City {
        residents: (0..120_000).collect(),
        tiles: vec![0x5a; 19 * 1024 * 1024].into(),
    };
    assert!(city.encode_postcard().is_err());
    let directory = tempfile::tempdir().unwrap();
    let store = Store::in_dir(directory.path());
    let key = SaveSlotKey::new("city").unwrap();
    let start = Instant::now();
    store.save("city", &city).unwrap();
    let saved = start.elapsed();
    let loaded: City = block_on(store.load_async(&key)).unwrap().value.unwrap();
    let elapsed = start.elapsed();
    assert!(loaded == city);
    let bytes = block_on(store.export_async(&key)).unwrap().unwrap();
    let payload = &bytes[wire::HEADER_BYTES..];
    eprintln!(
        "NSAV {} bytes, payload {} bytes, {} residents, save {:?}, load {:?}, round trip {:?}",
        bytes.len(),
        payload.len(),
        city.residents.len(),
        saved,
        elapsed - saved,
        elapsed
    );
    assert!(payload.len() > 18 * 1024 * 1024);
    assert!(City::decode_postcard(payload).is_err());
    let small = Store::in_dir(directory.path())
        .with_limits(SaveLimits::new(payload.len() - 1, 120_000).unwrap());
    assert!(matches!(
        small.load::<City>("city"),
        Err(SaveError::PayloadTooLarge(_))
    ));
    let few = Store::in_dir(directory.path())
        .with_limits(SaveLimits::new(payload.len(), 119_999).unwrap());
    assert!(matches!(
        few.load::<City>("city"),
        Err(SaveError::ElementBudgetExceeded { .. })
    ));
    assert!(matches!(few.save("other", &city), Err(SaveError::Codec(_))));
}

#[test]
fn custom_limits_cover_import_storage_and_hard_ceilings() {
    assert!(SaveLimits::new(HARD_MAX_PAYLOAD_BYTES + 1, 1).is_err());
    assert!(SaveLimits::new(1, usize::MAX).is_err());
    let huge = SaveLimits {
        max_payload_bytes: usize::MAX,
        max_collection_elements: usize::MAX,
    };
    assert_eq!(
        huge.max_save_bytes(),
        HARD_MAX_PAYLOAD_BYTES + wire::HEADER_BYTES
    );
    assert_eq!(huge.postcard().max_elements, HARD_MAX_COLLECTION_ELEMENTS);
    let backend = MemorySaveBackend::default();
    let key = SaveSlotKey::new("test").unwrap();
    let value = Blob {
        data: vec![1; 12].into(),
    };
    let bytes = Store::encode_snapshot(&value).unwrap();
    let store =
        SaveStore::with_backend(backend.clone()).with_limits(SaveLimits::new(12, 20).unwrap());
    assert!(matches!(
        block_on(store.import_async(&key, None, SaveOperationId(1), bytes.clone())),
        Err(SaveError::PayloadTooLarge(_))
    ));
    let writer = SaveStore::with_backend(backend);
    block_on(writer.import_typed_async::<Blob>(&key, None, SaveOperationId(2), bytes)).unwrap();
    assert!(matches!(
        block_on(store.load_async::<Blob>(&key)),
        Err(SaveError::PayloadTooLarge(_))
    ));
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
        Err(SaveError::ContainerTooLarge(_))
    ));
}

#[test]
fn truncated_primary_cannot_confirm_a_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let receipt = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let mut bytes = fs::read(&path).unwrap();
    bytes.pop();
    fs::write(&path, bytes).unwrap();
    assert!(matches!(
        block_on(store.backend().load_slot(&key)),
        Err(SaveError::Corrupt { .. })
    ));
    assert!(matches!(
        block_on(store.inspect_operation_async(&key, receipt.operation_id)),
        Err(SaveError::Corrupt { .. })
    ));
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
    let parent = nara_core::fs::CanonicalPath::resolve_existing(temp.path())
        .unwrap()
        .into_path_buf()
        .join("data");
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
    let ancestor = nara_core::fs::CanonicalPath::resolve_existing(temp.path())
        .unwrap()
        .into_path_buf()
        .join("data");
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
fn lost_strict_receipt_requires_successful_sync_under_slot_lock() {
    use std::sync::{Arc, atomic::AtomicUsize};

    let temp = tempfile::tempdir().unwrap();
    let mut backend = FileSaveBackend::in_dir(temp.path());
    backend.sync_fault = Some(super::file::SyncFault {
        path: temp.path().to_owned(),
        remaining: Arc::new(AtomicUsize::new(2)),
    });
    let store = SaveStore::with_backend(backend);
    let key = SaveSlotKey::new("slot").unwrap();
    let operation = SaveOperationId(42);
    let snapshot = Progress { checkpoint: 1 };
    assert!(
        matches!(block_on(store.commit_async(&key, None, operation, &snapshot)), Err(SaveError::Indeterminate { operation_id }) if operation_id == operation)
    );
    assert!(
        matches!(block_on(store.recover_commit_async(&key, None, operation)), Err(SaveError::Indeterminate { operation_id }) if operation_id == operation)
    );
    let receipt = block_on(store.recover_commit_async(&key, None, operation)).unwrap();
    assert_eq!(receipt.operation_id, operation);
    assert_eq!(receipt.durability, SaveDurability::Strict);
    assert_eq!(receipt.revision.revision, 1);
    let loaded = block_on(store.load_async::<Progress>(&key)).unwrap();
    assert_eq!(loaded.revision, Some(receipt.revision));
    assert_eq!(loaded.value, Some(snapshot));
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
fn blocked_slot_does_not_hold_other_slots_baselines() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    store.save("slow", &Progress { checkpoint: 1 }).unwrap();
    let first = store.save("fast", &Progress { checkpoint: 2 }).unwrap();

    let mut backend = store.backend().clone();
    let pause = FilePause::new(slot_path(&store, "slow", ".slot.nsav"), 1);
    backend.read_pause = Some(pause.clone());
    let store = Store::with_backend(backend);
    let (send, receive) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let slow = scope.spawn(|| store.load::<Progress>("slow"));
        pause.wait_until_paused();
        let store = &store;
        let fast = scope.spawn(move || {
            let before = store.load::<Progress>("fast").unwrap();
            let receipt = store.save("fast", &Progress { checkpoint: 3 }).unwrap();
            send.send((before, receipt)).unwrap();
        });
        let completed_while_blocked = receive.recv_timeout(Duration::from_secs(5));
        pause.resume();
        fast.join().unwrap();
        let (before, receipt) = completed_while_blocked.unwrap();
        assert_eq!(before.checkpoint, 2);
        assert_eq!(receipt.revision.revision, first.revision.revision + 1);
        assert_eq!(slow.join().unwrap().unwrap().checkpoint, 1);
        assert_eq!(store.load::<Progress>("fast").unwrap().checkpoint, 3);
    });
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
    let (second, loaded) =
        read_during_replacement(&store, &key, || store.backend().commit_blocking(request));
    let second = second.unwrap();
    let loaded = loaded.unwrap();
    assert_eq!(loaded.revision, Some(second.revision));
    assert_eq!(loaded.value, Some(Progress { checkpoint: 2 }));
    assert!(!loaded.recovered);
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
            let replacement = store.backend().commit_blocking(request);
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
    let above = nara_core::fs::CanonicalPath::resolve_existing(temp.path())
        .unwrap()
        .into_path_buf();
    let root = above.join("storage");
    fs::create_dir(&root).unwrap();
    for mut backend in [
        FileSaveBackend::in_dir(root.join("app/saves")),
        FileSaveBackend::in_dir_under(&root, root.join("other/saves")).unwrap(),
    ] {
        let calls = Arc::new(AtomicUsize::new(1));
        backend.sync_fault = Some(super::file::SyncFault {
            path: above.clone(),
            remaining: calls.clone(),
        });
        let receipt = SaveStore::with_backend(backend)
            .save("slot", &Progress { checkpoint: 1 })
            .unwrap();
        assert_eq!(receipt.durability, SaveDurability::Strict);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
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

#[test]
fn explicit_storage_root_must_exist_and_contain_the_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("storage");
    assert!(matches!(
        Store::in_dir_under(&root, root.join("app")),
        Err(SaveError::NotFound(_))
    ));
    fs::create_dir(&root).unwrap();
    for outside in [temp.path().join("other"), root.join("../other")] {
        assert!(matches!(
            Store::in_dir_under(&root, outside),
            Err(SaveError::UnsafePath(_))
        ));
    }
    let store = Store::in_dir_under(&root, root.join("app/saves")).unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    assert_eq!(store.load::<Progress>("slot").unwrap().checkpoint, 1);
}

#[cfg(unix)]
#[test]
fn late_writer_syncs_shared_root_while_intermediate_mkdir_is_unflushed() {
    use std::sync::{Arc, atomic::AtomicUsize};
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let app = root.join("app");
    let directory = app.join("saves");
    let pause = FilePause::new(app.clone(), 1);
    let mut creator = FileSaveBackend::in_dir_under(&root, &directory).unwrap();
    creator.create_pause = Some(pause.clone());
    let first = SaveStore::with_backend(creator);
    thread::scope(|scope| {
        let writer = scope.spawn(move || first.save("first", &Progress { checkpoint: 1 }));
        pause.wait_until_paused();
        assert!(app.is_dir() && !directory.exists());
        let mut late = FileSaveBackend::in_dir_under(&root, &directory).unwrap();
        late.sync_fault = Some(super::file::SyncFault {
            path: root.clone(),
            remaining: Arc::new(AtomicUsize::new(1)),
        });
        let second = SaveStore::with_backend(late);
        let value = Progress { checkpoint: 2 };
        let failed = second.save("second", &value);
        let published = slot_path(&second, "second", ".slot.nsav").exists();
        let retry = second.save("second", &value);
        pause.resume();
        assert!(matches!(failed, Err(SaveError::Io { path, .. }) if path == root));
        assert!(!published);
        assert_eq!(retry.unwrap().durability, SaveDurability::Strict);
        assert_eq!(
            writer.join().unwrap().unwrap().durability,
            SaveDurability::Strict
        );
    });
}

#[cfg(unix)]
#[test]
fn in_dir_constructed_after_concurrent_create_still_syncs_parent_directory() {
    use std::sync::{Arc, atomic::AtomicUsize};

    let temp = tempfile::tempdir().unwrap();
    let parent = nara_core::fs::CanonicalPath::resolve_existing(temp.path())
        .unwrap()
        .into_path_buf()
        .join("app");
    let directory = parent.join("saves");
    let pause = FilePause::new(directory.clone(), 1);
    let mut creator = FileSaveBackend::in_dir(&directory);
    creator.create_pause = Some(pause.clone());
    let first = SaveCommitRequest::put(
        SaveSlotKey::new("first").unwrap(),
        None,
        SaveOperationId(11),
        &Progress { checkpoint: 1 },
    )
    .unwrap();
    let second = SaveCommitRequest::put(
        SaveSlotKey::new("second").unwrap(),
        None,
        SaveOperationId(12),
        &Progress { checkpoint: 2 },
    )
    .unwrap();
    let (first_res, failed_res, retry_res) = thread::scope(|scope| {
        let first = scope.spawn(|| creator.commit_blocking(first));
        pause.wait_until_paused();
        // Construct the second backend AFTER `directory` is already visible on disk.
        let mut late = FileSaveBackend::in_dir(&directory);
        late.sync_fault = Some(super::file::SyncFault {
            path: parent.clone(),
            remaining: Arc::new(AtomicUsize::new(1)),
        });
        let failed = late.commit_blocking(second.clone());
        let retry = late.commit_blocking(second);
        pause.resume();
        (first.join().unwrap(), failed, retry)
    });
    assert!(matches!(failed_res, Err(SaveError::Io { path, .. }) if path == parent));
    assert_eq!(retry_res.unwrap().durability, SaveDurability::Strict);
    assert_eq!(first_res.unwrap().durability, SaveDurability::Strict);
}

#[derive(Debug, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "game.Progress", version = 3, transparent)]
struct Chapters(Vec<u8>);

#[test]
fn tighter_limits_never_recover_or_overwrite_an_intact_newer_revision() {
    let dir = tempfile::tempdir().unwrap();
    let writer = Store::in_dir(dir.path());
    let key = SaveSlotKey::new("chapters").unwrap();
    let small = Chapters(vec![1]);
    let large = Chapters(vec![1, 2, 3]);
    writer.save(key.as_str(), &small).unwrap();
    let second = writer.save(key.as_str(), &large).unwrap().revision;
    assert_eq!(second.revision, 2);
    let raw = block_on(writer.backend().load_slot(&key)).unwrap().unwrap();
    assert!(raw.backup().is_some());
    for limits in [
        SaveLimits::new(64, 1).unwrap(),
        SaveLimits::new(2, 8).unwrap(),
    ] {
        let reopened = Store::in_dir(dir.path()).with_limits(limits);
        for error in [
            block_on(writer.backend().load_slot(&key))
                .unwrap()
                .unwrap()
                .with_limits(limits)
                .decode::<Chapters>()
                .unwrap_err(),
            reopened
                .load_with_backup::<Chapters>(key.as_str())
                .unwrap_err(),
            block_on(reopened.load_async::<Chapters>(&key)).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                SaveError::ElementBudgetExceeded { .. } | SaveError::PayloadTooLarge(_)
            ));
        }
        assert!(reopened.save(key.as_str(), &small).is_err());
        assert!(reopened.overwrite(key.as_str(), &small).is_err());
        let current = writer.load_with_backup::<Chapters>(key.as_str()).unwrap();
        assert_eq!(current.revision, Some(second));
        assert_eq!(current.value, large);
    }
}

#[test]
fn typed_put_import_and_migration_obey_the_final_backend_budget() {
    fn check<B: SaveBackend + Sync>(store: SaveStore<B>) {
        let key = SaveSlotKey::new("chapters").unwrap();
        let tight = SaveLimits::new(128, 1).unwrap();
        let large = Chapters(vec![1, 2]);
        let put = SaveCommitRequest::put(key.clone(), None, SaveOperationId(1), &large).unwrap();
        let import = SaveCommitRequest::import_typed::<Chapters>(
            key.clone(),
            None,
            SaveOperationId(2),
            Store::encode_snapshot(&large).unwrap(),
        )
        .unwrap();
        let mut changed = SaveCommitRequest::put_with_limits(
            key.clone(),
            None,
            SaveOperationId(3),
            &Chapters(vec![]),
            tight,
        )
        .unwrap();
        changed.mutation = put.mutation.clone();
        let store = store.with_limits(tight);
        let reject = |request: SaveCommitRequest| {
            // IndexedDB calls the same preflight before opening its first transaction.
            assert!(matches!(
                request.clone().prepare_for(tight),
                Err(SaveError::ElementBudgetExceeded { .. })
            ));
            assert!(matches!(
                request.clone().with_limits(tight).prepare(),
                Err(SaveError::ElementBudgetExceeded { .. })
            ));
            assert!(matches!(
                block_on(store.backend().commit(request)),
                Err(SaveError::ElementBudgetExceeded { .. })
            ));
        };
        for request in [put, import, changed] {
            reject(request);
        }
        let old = Progress { checkpoint: 1 };
        let first = store.save(key.as_str(), &old).unwrap();
        let raw = block_on(store.backend().load_slot(&key))
            .unwrap()
            .unwrap()
            .with_limits(SaveLimits::default());
        let migration = raw
            .migration_request(key.clone(), SaveOperationId(4), |_: Progress| Ok(large))
            .unwrap()
            .unwrap();
        reject(migration);
        let current = store.load_with_backup::<Progress>(key.as_str()).unwrap();
        assert_eq!(current.revision, Some(first.revision));
        assert_eq!(current.value, old);
    }
    check(SaveStore::with_backend(MemorySaveBackend::default()));
    let dir = tempfile::tempdir().unwrap();
    check(Store::in_dir(dir.path()));
}

#[test]
fn backup_disk_full_discards_all_stages_before_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::in_dir(dir.path());
    let key = SaveSlotKey::new("main").unwrap();
    for checkpoint in 1..=3 {
        store.save("main", &Progress { checkpoint }).unwrap();
    }
    let primary = slot_path(&store, "main", ".slot.nsav");
    let files = [
        primary.clone(),
        primary.with_added_extension("bak1"),
        primary.with_added_extension("bak2"),
    ];
    let snapshot = || files.each_ref().map(|path| fs::read(path).unwrap());
    let before = snapshot();
    let revision = store
        .backend()
        .load_slot_blocking(&key)
        .unwrap()
        .unwrap()
        .revision;
    let id = SaveOperationId(42);
    for generation in 1..=3 {
        let mut backend = store.backend().clone();
        backend.fault = Some(file::WriteFault::BackupPartial(generation));
        let request =
            SaveCommitRequest::put(key.clone(), Some(revision), id, &Progress { checkpoint: 4 })
                .unwrap();
        assert!(matches!(
            backend.commit_blocking(request),
            Err(SaveError::QuotaExceeded { .. })
        ));
        assert_eq!(snapshot(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
        assert_eq!(backend.inspect_operation_blocking(&key, id).unwrap(), None);
    }
    store
        .commit(&key, Some(revision), id, &Progress { checkpoint: 4 })
        .unwrap();
    assert_eq!(
        fs::read(primary.with_added_extension("bak3")).unwrap(),
        before[2]
    );
}

#[test]
fn full_record_quota_and_staging_faults_preserve_generation() {
    use file::WriteFault::*;
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let value = Progress { checkpoint: 2 };
    let first = store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let path = slot_path(&store, "slot", ".slot.nsav");
    let before = fs::read(&path).unwrap();
    let attempt = |fault| {
        let mut backend = store.backend().clone();
        backend.fault = Some(fault);
        Store::with_backend(backend).commit(&key, Some(first.revision), SaveOperationId(42), &value)
    };
    let Err(SaveError::QuotaExceeded {
        required_bytes: Some(required),
        available_bytes: Some(0),
    }) = attempt(Space(Some(0)))
    else {
        panic!("missing full-record estimate")
    };
    assert!(required > before.len() as u64 + Store::encode_snapshot(&value).unwrap().len() as u64);
    for fault in [Space(Some(required - 1)), Create, Partial, Sync, Publish] {
        assert!(matches!(
            attempt(fault),
            Err(SaveError::QuotaExceeded { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }
    attempt(Space(Some(required))).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), required);
    let mut backend = store.backend().clone();
    backend.fault = Some(Space(None));
    Store::with_backend(backend)
        .overwrite("slot", &value)
        .unwrap();
}

#[test]
fn quota_after_publish_recovers_the_original_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let mut backend = FileSaveBackend::in_dir(temp.path());
    backend.fault = Some(file::WriteFault::Directory);
    let store = Store::with_backend(backend);
    let key = SaveSlotKey::new("slot").unwrap();
    let id = SaveOperationId(77);
    let result = store.commit(&key, None, id, &Progress { checkpoint: 1 });
    assert!(matches!(result, Err(SaveError::Indeterminate { operation_id }) if operation_id == id));
    let receipt = block_on(store.inspect_operation_async(&key, id))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.operation_id, id);
    assert_eq!(receipt.revision.revision, 1);
    assert_eq!(
        receipt.durability,
        if cfg!(unix) {
            SaveDurability::Strict
        } else {
            SaveDurability::Unknown
        }
    );
    assert!(
        store
            .backend()
            .take_indeterminate_source(SaveOperationId(78))
            .is_none()
    );
    assert!(matches!(
        store.backend().take_indeterminate_source(id),
        Some(SaveError::QuotaExceeded { .. })
    ));
}

#[cfg(windows)]
#[test]
fn a_copied_strict_receipt_cannot_be_certified_by_windows() {
    let temp = tempfile::tempdir().unwrap();
    let backend = FileSaveBackend::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    let id = SaveOperationId(77);
    let request =
        SaveCommitRequest::put(key.clone(), None, id, &Progress { checkpoint: 1 }).unwrap();
    let mut record = None;
    SaveSlotRecord::apply(
        &mut record,
        1,
        request.prepare().unwrap(),
        SaveDurability::Strict,
    )
    .unwrap();
    fs::write(backend.path(&key, ".slot.nsav"), record.unwrap().encode()).unwrap();
    assert!(
        matches!(backend.inspect_operation_sync(&key, id), Err(SaveError::ReceiptPresentButUnconfirmed { operation_id }) if operation_id == id)
    );
}

#[test]
fn managed_file_quota_event_carries_the_exact_shortfall() {
    let temp = tempfile::tempdir().unwrap();
    let mut backend = FileSaveBackend::in_dir(temp.path());
    backend.fault = Some(file::WriteFault::Space(Some(1)));
    let config = manager::SaveManagerConfig::for_app("game", "slot").unwrap();
    let mut slot =
        manager::DesktopSaveSlot::with_store_blocking(config, Store::with_backend(backend));
    let Err(SaveError::QuotaExceeded {
        required_bytes: Some(required),
        ..
    }) = slot.checkpoint_blocking(Progress { checkpoint: 1 })
    else {
        panic!("missing quota error")
    };
    assert!(slot.drain_events().any(
        |event| matches!(event,SaveLifecycleEvent::Failed(_,SaveFailure{
        quota_exceeded:true,required_bytes:Some(bytes),available_bytes:Some(1),..
    }) if bytes==required)
    ));
}

mod rolling;
