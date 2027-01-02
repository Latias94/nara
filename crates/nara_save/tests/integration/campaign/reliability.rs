use super::*;

fn invalid_history(dir: &Path, damage: &str) -> Store {
    let store = populate(dir, 4).with_limits(SaveLimits::new(64, 8).unwrap());
    let path = primary(dir).with_added_extension("bak1");
    let mut bytes = fs::read(&path).unwrap();
    match damage {
        "version" => bytes[4] ^= 2,
        "flags" => bytes[8] ^= 1,
        "oversized" => bytes.resize(store.limits().max_save_bytes() + 1, 0),
        "schema" => {
            bytes = Store::encode_snapshot(&Campaign {
                checkpoint: 3,
                ironman: true,
            })
            .unwrap()
        }
        "hash" => {
            #[derive(Schema)]
            #[schema(crate = "nara_reflect", id = "game.OtherProgress", version = 1)]
            struct Other {
                checkpoint: u64,
            }
            bytes = Store::encode_snapshot(&Other { checkpoint: 3 }).unwrap();
        }
        _ => unreachable!(),
    }
    fs::write(path, bytes).unwrap();
    store
}

#[test]
fn invalid_backup_headers_and_oversized_files_stop_rotation_without_blocking_saves() {
    for damage in ["version", "flags", "oversized"] {
        let dir = tempfile::tempdir().unwrap();
        let store = invalid_history(dir.path(), damage);
        store
            .overwrite("main", &Progress { checkpoint: 5 })
            .unwrap();
        assert_eq!(store.load::<Progress>("main").unwrap().checkpoint, 5);
        for (index, checkpoint) in [(1, 4), (2, 2), (3, 1)] {
            let path = primary(dir.path()).with_added_extension(format!("bak{index}"));
            assert_eq!(
                decode_typed_snapshot::<Progress>(&fs::read(path).unwrap())
                    .unwrap()
                    .checkpoint,
                checkpoint
            );
        }
    }
}

#[test]
fn recovery_skips_unusable_historical_generations_and_preserves_primary_error() {
    for damage in ["version", "flags", "oversized", "schema", "hash"] {
        let dir = tempfile::tempdir().unwrap();
        let store = invalid_history(dir.path(), damage);
        fs::write(primary(dir.path()), []).unwrap();
        let result = store.load_with_recovery::<Progress>("main").unwrap();
        assert_eq!(result.source, SaveRecoverySource::Backup(2));
        assert_eq!(result.payload.checkpoint, 2);
        assert!(matches!(
            result.primary_error,
            Some(SaveError::Corrupt { .. })
        ));
    }
}

#[test]
fn recovery_propagates_unsafe_backup_entries() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 4);
    let path = primary(dir.path());
    fs::write(&path, []).unwrap();
    let backup = path.with_added_extension("bak1");
    fs::remove_file(&backup).unwrap();
    fs::create_dir(&backup).unwrap();
    assert!(
        matches!(store.load_with_recovery::<Progress>("main"), Err(SaveError::UnsafePath(found)) if found == backup)
    );
}

#[test]
fn missing_primary_cannot_resurrect_stray_backups() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 3);
    let key = SaveSlotKey::new("main").unwrap();
    let path = primary(dir.path());
    fs::remove_file(&path).unwrap();
    assert!(path.with_added_extension("bak1").is_file());
    assert!(
        matches!(store.load_with_recovery::<Progress>("main"), Err(SaveError::NotFound(location)) if location == key.location())
    );
    assert!(
        matches!(block_on(store.backend().load_with_recovery(&key)), Err(SaveError::NotFound(location)) if location == key.location())
    );
}

#[test]
fn manager_and_store_recover_v1_sidecar_after_v3_container_loss() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 1);
    let key = SaveSlotKey::new("main").unwrap();
    let config = SaveManagerConfig::<Campaign>::for_app("game", "main")
        .unwrap()
        .with_migration_chain(upgrades());
    let slot = DesktopSaveSlot::try_with_store_blocking(config.clone(), Store::in_dir(dir.path()))
        .unwrap();
    let mut manager = SaveManager::<Campaign>::default();
    manager.try_insert(slot).unwrap();
    let expected = Campaign {
        checkpoint: 1,
        ironman: true,
    };
    assert_eq!(store.load::<Campaign>("main").unwrap(), expected);
    assert!(matches!(
        store.load_with_recovery_and_chain::<Progress>("main", &upgrades()),
        Err(SaveError::MigrationChain(
            MigrationError::NewerThanSupported {
                found: 3,
                supported: 1
            }
        ))
    ));
    let path = primary(dir.path());
    let old = fs::read(path.with_added_extension("bak1")).unwrap();
    assert_eq!(
        decode_typed_snapshot::<Progress>(&old).unwrap().checkpoint,
        1
    );
    fs::write(&path, b"truncated").unwrap();
    for recovered in [
        block_on(manager.load_with_recovery("main")).unwrap(),
        store
            .load_with_recovery_and_chain::<Campaign>("main", &upgrades())
            .unwrap(),
        block_on(store.load_with_recovery_and_chain_async::<Campaign>(&key, &upgrades())).unwrap(),
    ] {
        assert_eq!(recovered.source, SaveRecoverySource::Backup(1));
        assert!(matches!(
            recovered.primary_error,
            Some(SaveError::Corrupt { .. })
        ));
        assert_eq!(recovered.payload, expected);
    }
    assert_eq!(fs::read(path).unwrap(), b"truncated");
    assert_eq!(
        manager
            .get("main")
            .unwrap()
            .observed_revision()
            .unwrap()
            .revision,
        2
    );
}

#[test]
fn migrated_postcard_failures_retain_their_kind_and_slot_location() {
    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "game.Progress", version = 3)]
    struct Roster {
        levels: Vec<u16>,
    }
    let store = SaveStore::with_backend(MemorySaveBackend::default())
        .with_limits(SaveLimits::new(1024, 1).unwrap());
    let key = SaveSlotKey::new("main").unwrap();
    store.save("main", &Progress { checkpoint: 5 }).unwrap();
    let slot = block_on(store.backend().load_slot(&key)).unwrap().unwrap();
    let mut chain = SaveMigrationChain::new();
    chain
        .register(SaveMigrationStep::new(1, 3, |_| Ok(vec![])))
        .unwrap();
    assert!(
        matches!(slot.decode_with_chain::<Campaign>(&chain), Err(SaveError::Decode {path, ..}) if path == key.location())
    );
    let mut chain = SaveMigrationChain::new();
    chain
        .register(SaveMigrationStep::new(1, 3, |_| {
            Ok(Roster { levels: vec![1, 2] }.encode_postcard()?)
        }))
        .unwrap();
    assert!(
        matches!(slot.decode_with_chain::<Roster>(&chain), Err(SaveError::ElementBudgetExceeded {path, ..}) if path == key.location())
    );
}

#[test]
fn direct_chain_commit_preserves_embedded_source_and_rejects_stale_requests() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("main").unwrap();
    let chain = upgrades();
    let migrate = |id| {
        block_on(store.commit_with_chain_async::<Campaign>(&key, SaveOperationId(id), &chain))
            .unwrap()
    };
    assert!(migrate(1).is_none());
    store.save("main", &Progress { checkpoint: 1 }).unwrap();
    let read = || block_on(store.backend().load_slot(&key)).unwrap().unwrap();
    let stale = read()
        .migration_chain_request::<Campaign>(key.clone(), SaveOperationId(2), &chain)
        .unwrap()
        .unwrap();
    store.save("main", &Progress { checkpoint: 2 }).unwrap();
    assert!(matches!(
        block_on(store.backend().commit(stale)),
        Err(SaveError::Conflict { .. })
    ));
    let before = read();
    let receipt = migrate(3).unwrap();
    assert_eq!(receipt.revision.revision, 3);
    let after = read();
    assert_eq!(after.backup(), before.primary());
    assert_eq!(
        after.decode::<Campaign>().unwrap().value,
        Some(Campaign {
            checkpoint: 2,
            ironman: true
        })
    );
    assert!(migrate(4).is_none());
    assert_eq!(read().revision, receipt.revision);
    block_on(store.delete_async(&key, Some(receipt.revision), SaveOperationId(5))).unwrap();
    assert!(migrate(6).is_none());
}
