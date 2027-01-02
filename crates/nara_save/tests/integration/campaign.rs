use std::{
    fs,
    path::{Path, PathBuf},
};

use super::memory::Progress;
use nara_app::tasks::block_on;
use nara_reflect::Schema;
use nara_save::{manager::DesktopSaveSlot, *};

type Store = SaveStore<FileSaveBackend>;

mod reliability;

#[derive(Debug, Schema, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.Progress", version = 3)]
struct Campaign {
    checkpoint: u16,
    ironman: bool,
}

fn step(from: u32, to: u32) -> SaveMigrationStep {
    SaveMigrationStep::new(from, to, Ok)
}

fn upgrades() -> SaveMigrationChain {
    let mut chain = SaveMigrationChain::new();
    chain
        .register(SaveMigrationStep::new(2, 3, |bytes| {
            let old = Progress::decode_postcard(&bytes)?;
            Ok(Campaign {
                checkpoint: old.checkpoint,
                ironman: true,
            }
            .encode_postcard()?)
        }))
        .unwrap();
    chain.register(step(1, 2)).unwrap();
    chain
}

#[test]
fn paths_are_exact_and_coverage_includes_bypassed_versions() {
    let mut chain = SaveMigrationChain::new();
    for to in [0, 1] {
        assert!(matches!(
            chain.register(step(1, to)),
            Err(MigrationError::InvalidStep { .. })
        ));
    }
    chain.register(step(1, 3)).unwrap();
    assert!(matches!(
        chain.register(step(1, 2)),
        Err(MigrationError::DuplicateStep { from_version: 1 })
    ));
    assert!(matches!(
        chain.migrate(1, vec![], 2),
        Err(MigrationError::Gap { .. })
    ));
    assert!(matches!(
        chain.validate_coverage(1, 3),
        Err(MigrationError::Gap {
            from_version: 2,
            ..
        })
    ));
    chain.register(step(2, 3)).unwrap();
    chain.validate_coverage(1, 3).unwrap();
    assert_eq!(
        chain.migrate(1, vec![7], 3).unwrap(),
        MigrationOutcome {
            payload: vec![7],
            from_version: 1,
            to_version: 3,
            steps_applied: vec![(1, 3)]
        }
    );
    assert_eq!(
        chain.migrate(4, vec![], 3),
        Err(MigrationError::NewerThanSupported {
            found: 4,
            supported: 3
        })
    );
    chain.validate_coverage(u32::MAX, u32::MAX).unwrap();
    assert!(
        chain
            .migrate(u32::MAX, vec![], u32::MAX)
            .unwrap()
            .steps_applied
            .is_empty()
    );
}

#[test]
fn step_ceiling_and_gaps_are_checked_before_callbacks() {
    let mut chain = SaveMigrationChain::new();
    chain
        .register(SaveMigrationStep::new(0, 1, |_| panic!("preflight first")))
        .unwrap();
    let limit = SaveMigrationChain::MAX_STEPS as u32;
    assert!(matches!(
        chain.migrate(0, vec![], 2),
        Err(MigrationError::Gap { .. })
    ));
    for from in 1..=limit {
        chain.register(step(from, from + 1)).unwrap();
    }
    assert!(matches!(
        chain.migrate(0, vec![], limit + 1),
        Err(MigrationError::StepLimit { .. })
    ));
    assert!(matches!(
        chain.validate_coverage(0, limit + 1),
        Err(MigrationError::StepLimit { .. })
    ));
    assert_eq!(
        chain
            .migrate(1, vec![], limit + 1)
            .unwrap()
            .steps_applied
            .len(),
        limit as usize
    );
}

#[test]
fn conversion_failure_names_the_edge_and_stops_the_chain() {
    let mut chain = SaveMigrationChain::new();
    chain
        .register(SaveMigrationStep::new(1, 2, |_| {
            Err(SaveError::Migration("bad roster".into()))
        }))
        .unwrap();
    chain
        .register(SaveMigrationStep::new(2, 3, |_| {
            panic!("failed conversion")
        }))
        .unwrap();
    assert!(matches!(
        chain.migrate(1, vec![], 3),
        Err(MigrationError::StepFailed {
            from_version: 1,
            to_version: 2,
            ..
        })
    ));
}

#[test]
fn typed_read_is_non_mutating_and_manager_commits_once_with_evidence() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("main").unwrap();
    let first = store.save("main", &Progress { checkpoint: 27 }).unwrap();
    let before = block_on(store.export_async(&key)).unwrap();
    let report = block_on(store.load_with_chain_async::<Campaign>(&key, &upgrades()))
        .unwrap()
        .unwrap();
    assert_eq!(report.steps_applied, [(1, 2), (2, 3)]);
    assert_eq!(report.loaded.revision, Some(first.revision));
    assert_eq!(
        report.loaded.value,
        Campaign {
            checkpoint: 27,
            ironman: true
        }
    );
    assert_eq!(before, block_on(store.export_async(&key)).unwrap());
    let backend = store.backend().clone();
    let config = SaveManagerConfig::<Campaign>::for_app("game", "main")
        .unwrap()
        .with_migration_chain(upgrades());
    let slot = DesktopSaveSlot::try_with_store_blocking(config, store).unwrap();
    assert_eq!(slot.snapshot(), Some(&report.loaded.value));
    let raw = block_on(backend.load_slot(&key)).unwrap().unwrap();
    assert_eq!(raw.revision.revision, 2);
    assert_eq!(raw.backup(), before.as_deref());
    assert!(
        raw.decode_with_chain::<Campaign>(&upgrades())
            .unwrap()
            .unwrap()
            .steps_applied
            .is_empty()
    );
    assert!(matches!(
        raw.decode_with_chain::<Progress>(&upgrades()),
        Err(SaveError::MigrationChain(
            MigrationError::NewerThanSupported { .. }
        ))
    ));
}

#[test]
fn chain_checks_digest_and_intermediate_size_before_conversion() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let key = SaveSlotKey::new("main").unwrap();
    let first = store.save("main", &Progress { checkpoint: 1 }).unwrap();
    let mut bytes = block_on(store.export_async(&key)).unwrap().unwrap();
    let mut chain = SaveMigrationChain::new();
    chain
        .register(SaveMigrationStep::new(1, 2, |_| Ok(vec![0; 4])))
        .unwrap();
    chain
        .register(SaveMigrationStep::new(2, 3, |_| panic!("over budget")))
        .unwrap();
    let slot = |bytes| {
        LoadedSaveSlot::new(
            first.revision,
            store.backend().capabilities(),
            Some(bytes),
            None,
            key.location(),
        )
        .with_limits(SaveLimits::new(3, 100).unwrap())
    };
    assert!(matches!(
        slot(bytes.clone()).decode_with_chain::<Campaign>(&chain),
        Err(SaveError::MigrationChain(
            MigrationError::PayloadTooLarge { .. }
        ))
    ));
    *bytes.last_mut().unwrap() ^= 1;
    assert!(matches!(
        slot(bytes).decode_with_chain::<Campaign>(&chain),
        Err(SaveError::Corrupt { .. })
    ));
}

fn primary(dir: &Path) -> PathBuf {
    dir.join(format!("{}.slot.nsav", blake3::hash(b"main")))
}

fn populate(dir: &Path, count: u16) -> Store {
    let store = Store::in_dir(dir);
    for checkpoint in 1..=count {
        store.save("main", &Progress { checkpoint }).unwrap();
    }
    store
}

#[test]
fn committing_a_migrated_read_preserves_the_original_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 1);
    let key = SaveSlotKey::new("main").unwrap();
    let before = block_on(store.export_async(&key)).unwrap().unwrap();
    let report = block_on(store.load_with_chain_async::<Campaign>(&key, &upgrades()))
        .unwrap()
        .unwrap();
    store
        .commit(
            &key,
            report.loaded.revision,
            SaveOperationId(10),
            &report.loaded.value,
        )
        .unwrap();
    assert_eq!(
        fs::read(primary(dir.path()).with_added_extension("bak1")).unwrap(),
        before
    );
    assert!(matches!(
        store.load_with_recovery::<Progress>("main"),
        Err(SaveError::SchemaVersionMismatch {
            found: 3,
            expected: 1
        })
    ));
}

#[test]
fn a_hole_in_history_does_not_evict_an_older_intact_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 4);
    let path = primary(dir.path());
    fs::write(path.with_added_extension("bak1"), b"broken").unwrap();
    store.save("main", &Progress { checkpoint: 5 }).unwrap();
    for (index, checkpoint) in [(1, 4), (2, 2), (3, 1)] {
        let bytes = fs::read(path.with_added_extension(format!("bak{index}"))).unwrap();
        assert_eq!(
            decode_typed_snapshot::<Progress>(&bytes)
                .unwrap()
                .checkpoint,
            checkpoint
        );
    }
}

#[test]
fn recovery_checks_each_generation_and_reports_the_original_damage() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 5);
    let path = primary(dir.path());
    let key = SaveSlotKey::new("main").unwrap();
    let current = store.load_with_recovery::<Progress>("main").unwrap();
    assert_eq!(current.source, SaveRecoverySource::Primary);
    assert!(current.primary_error.is_none());
    assert_eq!(current.payload.checkpoint, 5);
    assert!(!path.with_added_extension("bak4").exists());
    fs::write(&path, b"NSAC").unwrap();
    for index in 1..=3 {
        let result = store.load_with_recovery::<Progress>("main").unwrap();
        assert_eq!(result.source, SaveRecoverySource::Backup(index));
        assert_eq!(result.payload.checkpoint, 5 - index as u16);
        assert!(matches!(
            result.primary_error,
            Some(SaveError::Corrupt { .. })
        ));
        let raw = block_on(store.backend().load_with_recovery(&key)).unwrap();
        assert_eq!(raw.source, result.source);
        assert_eq!(
            decode_typed_snapshot::<Progress>(&raw.payload).unwrap(),
            result.payload
        );
        let backup = path.with_added_extension(format!("bak{index}"));
        let mut bytes = fs::read(&backup).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(backup, bytes).unwrap();
    }
    assert!(matches!(
        store.load_with_recovery::<Progress>("main"),
        Err(SaveError::Corrupt { .. })
    ));
    assert_eq!(fs::read(path).unwrap(), b"NSAC");
}

#[test]
fn manager_can_inspect_a_damaged_slot_without_replacing_its_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 4);
    let manager =
        SaveManager::<Progress>::open_named_with_store(store, "main", SaveLimits::default())
            .unwrap();
    let path = primary(dir.path());
    fs::write(&path, b"broken").unwrap();
    fs::write(path.with_added_extension("bak1"), b"broken").unwrap();
    let recovered = block_on(manager.load_with_recovery("main")).unwrap();
    assert_eq!(recovered.source, SaveRecoverySource::Backup(2));
    assert_eq!(recovered.payload.checkpoint, 2);
    assert_eq!(manager.snapshot("main").unwrap().checkpoint, 4);
    assert_eq!(fs::read(path).unwrap(), b"broken");
}

#[test]
fn backup_failure_and_conflict_leave_primary_and_receipt_intact() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 1);
    let path = primary(dir.path());
    let before = fs::read(&path).unwrap();
    let backup = path.with_added_extension("bak1");
    fs::create_dir(&backup).unwrap();
    assert!(matches!(
        store.save("main", &Progress { checkpoint: 2 }),
        Err(SaveError::UnsafePath(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    fs::remove_dir(backup).unwrap();
    let next = store.save("main", &Progress { checkpoint: 2 }).unwrap();
    assert_eq!(next.revision.revision, 2);
    assert!(matches!(
        Store::in_dir(dir.path()).save("main", &Progress { checkpoint: 3 }),
        Err(SaveError::Conflict { .. })
    ));
    assert!(!path.with_added_extension("bak2").exists());
}

#[test]
fn policy_shrinks_history_and_delete_prevents_resurrection() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 4);
    let path = primary(dir.path());
    let policy = |max_backups| {
        store
            .backend()
            .clone()
            .with_backup_policy(RollingBackupPolicy { max_backups })
    };
    assert_eq!(policy(usize::MAX).rolling_backup_policy().max_backups, 16);
    let reduced = Store::with_backend(policy(1));
    reduced
        .overwrite("main", &Progress { checkpoint: 5 })
        .unwrap();
    assert!(path.with_added_extension("bak1").is_file());
    assert!(!path.with_added_extension("bak2").exists());
    assert!(!path.with_added_extension("bak3").exists());
    reduced.delete("main").unwrap();
    assert!(!path.with_added_extension("bak1").exists());
    assert!(matches!(
        store.load_with_recovery::<Progress>("main"),
        Err(SaveError::NotFound(_))
    ));
    let disabled = Store::with_backend(policy(0));
    for checkpoint in [6, 7] {
        disabled
            .overwrite("main", &Progress { checkpoint })
            .unwrap();
    }
    assert!(!path.with_added_extension("bak1").exists());
}

#[test]
fn raw_imports_advance_external_history_and_future_formats_never_fall_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = populate(dir.path(), 1);
    let key = SaveSlotKey::new("main").unwrap();
    let mut revision = block_on(store.backend().load_slot(&key))
        .unwrap()
        .unwrap()
        .revision;
    for checkpoint in 2..=4 {
        let bytes = Store::encode_snapshot(&Progress { checkpoint }).unwrap();
        revision = block_on(store.import_async(
            &key,
            Some(revision),
            SaveOperationId(u128::from(checkpoint)),
            bytes,
        ))
        .unwrap()
        .revision;
    }
    let path = primary(dir.path());
    let latest = fs::read(path.with_added_extension("bak1")).unwrap();
    assert_eq!(
        decode_typed_snapshot::<Progress>(&latest)
            .unwrap()
            .checkpoint,
        3
    );
    let mut bytes = fs::read(&path).unwrap();
    let start = 32 + 25 * usize::from(bytes[7]) + 32;
    bytes[start + 4] = 2;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        store.load_with_recovery::<Progress>("main"),
        Err(SaveError::UnsupportedFormatVersion(2))
    ));
    bytes[start + 4] = 1;
    bytes[start + 64] ^= 1;
    fs::write(&path, bytes).unwrap();
    assert_eq!(
        store
            .load_with_recovery::<Progress>("main")
            .unwrap()
            .payload
            .checkpoint,
        3
    );
}

#[test]
fn scoped_slot_names_are_canonical_and_reject_injection() {
    use SaveSlotClass::*;
    for (class, prefix) in [
        (Manual, "manual"),
        (QuickSave, "quick"),
        (BattleAutosave, "battle_auto"),
        (CampaignIronman, "ironman"),
    ] {
        let id = ScopedSlotId::new(class, "A_1-z").unwrap();
        assert_eq!(id.to_string(), format!("{prefix}/A_1-z"));
        assert_eq!(id.name(), "A_1-z");
        assert_eq!(id.as_str().parse::<ScopedSlotId>().unwrap(), id);
        assert_eq!(id.key(), &SaveSlotKey::new(id.as_str()).unwrap());
        for invalid in [
            "",
            "..",
            "../x",
            "a/b",
            "aux",
            "one.bak1",
            "a:b",
            "x ",
            &"z".repeat(247),
        ] {
            assert!(ScopedSlotId::new(class, invalid).is_err());
            assert!(SaveSlotKey::new(&format!("{prefix}/{invalid}")).is_err());
        }
    }
    for invalid in ["manual", "MANUAL/x", "unknown/x", "/x", "manual//x"] {
        assert!(invalid.parse::<ScopedSlotId>().is_err());
    }
    assert!(SaveStore::for_app_role("campaign", "manual/x").is_err());
}

#[test]
fn identical_names_are_independent_across_classes_and_manager_lists() {
    use SaveSlotClass::*;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::in_dir(dir.path());
    let slots = [Manual, QuickSave, BattleAutosave, CampaignIronman]
        .map(|class| ScopedSlotId::new(class, "same").unwrap());
    let mut manager = SaveManager::<Progress>::default();
    for (slot, checkpoint) in slots.iter().zip(1..) {
        store.save(slot.as_str(), &Progress { checkpoint }).unwrap();
        let config = SaveManagerConfig::for_app("game", slot.as_str()).unwrap();
        manager
            .try_insert(
                DesktopSaveSlot::try_with_store_blocking(config, Store::in_dir(dir.path()))
                    .unwrap(),
            )
            .unwrap();
    }
    store
        .save("battle_auto/same", &Progress { checkpoint: 99 })
        .unwrap();
    store.delete("quick/same").unwrap();
    assert_eq!(
        store.load::<Progress>("ironman/same").unwrap().checkpoint,
        4
    );
    assert_eq!(store.load::<Progress>("manual/same").unwrap().checkpoint, 1);
    assert_eq!(
        list_by_class(&slots, Manual).collect::<Vec<_>>(),
        [&slots[0]]
    );
    assert_eq!(
        manager.list_by_class(BattleAutosave).collect::<Vec<_>>(),
        ["battle_auto/same"]
    );
}
