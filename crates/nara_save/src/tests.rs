use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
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

mod settings {
    use crate::{
        EffectiveSetting, MemorySaveBackend, SaveStore, SettingClampReason, SettingConstraint,
        SettingDescriptor, SettingValue, SettingsError, SettingsGroup, SettingsLayer,
        SettingsRegistry, SettingsSnapshot,
    };
    use SettingValue::{Choice, Float, Int};
    use SettingsLayer::{Platform, Project, Session, User};

    const QUALITY: &str = "graphics.quality";
    const FPS: &str = "graphics.fps";

    #[test]
    fn save_plugin_installs_the_registry_for_engine_and_game_groups() {
        let mut app = nara_app::App::new();
        app.add_plugin(crate::manager::SavePlugin::default())
            .unwrap();
        let mut settings = app.world_mut().unwrap().resource_mut::<SettingsRegistry>();
        for group in [
            SettingsGroup::graphics(),
            SettingsGroup::audio(),
            SettingsGroup::locale(),
            SettingsGroup::controls(),
            SettingsGroup::accessibility(),
            SettingsGroup::new("gameplay"),
        ] {
            settings.register_group(group).unwrap();
        }
        assert_eq!(
            settings.register_group(SettingsGroup::audio()),
            Err(SettingsError::DuplicateGroup("audio".into()))
        );
    }

    fn registry() -> SettingsRegistry {
        let mut settings = SettingsRegistry::default();
        settings.register_group(SettingsGroup::graphics()).unwrap();
        for (key, default, constraint) in [
            (
                QUALITY,
                Choice("medium".into()),
                SettingConstraint::AllowedChoices {
                    choices: vec!["low".into(), "medium".into(), "high".into()],
                },
            ),
            (
                FPS,
                Int(30),
                SettingConstraint::IntRange { min: 15, max: 240 },
            ),
        ] {
            settings
                .register_descriptor(SettingDescriptor {
                    key: key.into(),
                    group: "graphics".into(),
                    default,
                    constraints: vec![constraint],
                    description: String::new(),
                })
                .unwrap();
        }
        settings
    }

    fn webgpu() -> SettingConstraint {
        SettingConstraint::PlatformCap {
            max_choice_index: Some(0),
            max_int: None,
            max_float: None,
            reason: "WebGPU device limit".into(),
        }
    }

    #[test]
    fn clearing_each_override_reveals_the_previous_layer_and_its_source() {
        let mut settings = registry();
        let layers = [
            (SettingsLayer::Default, 40),
            (Project, 50),
            (Platform, 60),
            (User, 90),
            (Session, 120),
        ];
        for (layer, value) in layers {
            settings.set(layer, FPS, Int(value)).unwrap();
        }
        for (layer, value) in layers.into_iter().rev() {
            assert_eq!(
                settings.resolve(FPS).unwrap(),
                EffectiveSetting {
                    key: FPS.into(),
                    effective: Int(value),
                    source_layer: layer,
                    authored_user: (layer >= User).then_some(Int(90)),
                    clamped: None,
                }
            );
            settings.clear(layer, FPS).unwrap();
        }
        let group = settings.resolve_group("graphics");
        assert_eq!(group.len(), 2);
        assert_eq!(group[0].effective, Int(30));
        assert_eq!(group[0].source_layer, SettingsLayer::Default);
        assert_eq!(group[1].key, QUALITY);
    }

    #[test]
    fn removing_webgpu_cap_immediately_restores_the_authored_choice() {
        let mut settings = registry();
        let high = Choice("high".into());
        settings.set(User, QUALITY, high.clone()).unwrap();
        settings.set_platform_cap(QUALITY, webgpu()).unwrap();
        let low = Choice("low".into());
        assert_eq!(
            settings.resolve(QUALITY).unwrap(),
            EffectiveSetting {
                key: QUALITY.into(),
                effective: low.clone(),
                authored_user: Some(high.clone()),
                source_layer: User,
                clamped: Some(SettingClampReason {
                    constraint: "PlatformCap".into(),
                    requested: high.clone(),
                    effective: low,
                    reason: "WebGPU device limit".into(),
                }),
            }
        );
        settings.clear_platform_cap(QUALITY).unwrap();
        let desktop = settings.resolve(QUALITY).unwrap();
        assert_eq!(desktop.effective, high);
        assert_eq!(desktop.clamped, None);
    }

    #[test]
    fn saved_layer_is_deterministic_and_excludes_transient_values_and_caps() {
        let mut settings = registry();
        settings.set(User, QUALITY, Choice("high".into())).unwrap();
        settings.set(User, FPS, Int(300)).unwrap();
        settings.set(Platform, FPS, Int(45)).unwrap();
        settings.set(Session, FPS, Int(60)).unwrap();
        settings.set_platform_cap(QUALITY, webgpu()).unwrap();
        let snapshot = settings.snapshot_layer(User);
        let mut desktop = registry();
        desktop.set(User, FPS, Int(300)).unwrap();
        desktop.set(User, QUALITY, Choice("high".into())).unwrap();
        type MemoryStore = SaveStore<MemorySaveBackend>;
        assert_eq!(
            MemoryStore::encode_snapshot(&snapshot).unwrap(),
            MemoryStore::encode_snapshot(&desktop.snapshot_layer(User)).unwrap()
        );
        let store = MemoryStore::with_backend(MemorySaveBackend::default());
        store.save("settings", &snapshot).unwrap();
        let mut restored = registry();
        restored
            .restore_layer(User, store.load::<SettingsSnapshot>("settings").unwrap())
            .unwrap();
        assert_eq!(
            restored.resolve(QUALITY).unwrap().effective,
            Choice("high".into())
        );
        let fps = restored.resolve(FPS).unwrap();
        assert_eq!(fps.source_layer, User);
        assert_eq!(fps.authored_user, Some(Int(300)));
        assert_eq!(fps.effective, Int(240));
        restored.clear(User, FPS).unwrap();
        assert_eq!(restored.resolve(FPS).unwrap().effective, Int(30));
    }

    #[test]
    fn snapshot_wire_distinguishes_all_value_variants() {
        let snapshot = SettingsSnapshot {
            values: [
                ("on".into(), SettingValue::Bool(true)),
                ("count".into(), Int(i64::MIN)),
                ("gain".into(), Float(0.125)),
                ("name".into(), SettingValue::Text("高".into())),
                ("tier".into(), Choice("高".into())),
            ]
            .into(),
        };
        assert_eq!(
            crate::round_trip_typed_snapshot(&snapshot).unwrap(),
            snapshot
        );
    }

    #[test]
    fn invalid_writes_and_partial_imports_leave_the_layer_intact() {
        let mut settings = registry();
        settings.set(User, FPS, Int(60)).unwrap();
        assert_eq!(
            settings.set(User, QUALITY, Int(1)),
            Err(SettingsError::TypeMismatch(QUALITY.into()))
        );
        assert_eq!(
            settings.set(User, QUALITY, Choice("ultra".into())),
            Err(SettingsError::InvalidValue(QUALITY.into()))
        );
        let snapshot = SettingsSnapshot {
            values: [(FPS.into(), Int(90)), ("missing".into(), Int(0))].into(),
        };
        assert_eq!(
            settings.restore_layer(User, snapshot),
            Err(SettingsError::UnknownKey("missing".into()))
        );
        assert_eq!(settings.resolve(FPS).unwrap().effective, Int(60));
        assert!(settings.resolve("missing").is_none());
        settings
            .set_platform_cap(
                FPS,
                SettingConstraint::PlatformCap {
                    max_choice_index: None,
                    max_int: Some(45),
                    max_float: None,
                    reason: "battery saver".into(),
                },
            )
            .unwrap();
        assert_eq!(
            settings.set_platform_cap(FPS, webgpu()),
            Err(SettingsError::InvalidConstraint(FPS.into()))
        );
        assert_eq!(settings.resolve(FPS).unwrap().effective, Int(45));
    }

    #[test]
    fn float_cap_and_range_keep_the_original_request_and_reject_nonfinite_values() {
        let mut settings = SettingsRegistry::default();
        settings.register_group(SettingsGroup::audio()).unwrap();
        let key = "audio.volume";
        settings
            .register_descriptor(SettingDescriptor {
                key: key.into(),
                group: "audio".into(),
                default: Float(1.0),
                constraints: vec![SettingConstraint::FloatRange { min: 0.0, max: 1.0 }],
                description: String::new(),
            })
            .unwrap();
        settings.set(User, key, Float(2.0)).unwrap();
        settings
            .set_platform_cap(
                key,
                SettingConstraint::PlatformCap {
                    max_int: None,
                    max_choice_index: None,
                    max_float: Some(0.5),
                    reason: "headphones".into(),
                },
            )
            .unwrap();
        assert_eq!(
            settings.set(User, key, Float(f64::NAN)),
            Err(SettingsError::InvalidValue(key.into()))
        );
        let clamp = settings.resolve(key).unwrap().clamped.unwrap();
        assert_eq!(clamp.requested, Float(2.0));
        assert_eq!(clamp.effective, Float(0.5));
        settings.clear_platform_cap(key).unwrap();
        assert_eq!(settings.resolve(key).unwrap().effective, Float(1.0));
    }
}

#[test]
fn overwrite_observes_an_existing_slot_once_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let key = SaveSlotKey::new("progress").unwrap();
    let original = Store::in_dir(dir.path());
    let first = original
        .save(key.as_str(), &Progress { checkpoint: 1 })
        .unwrap();

    let reopened = Store::in_dir(dir.path());
    assert!(matches!(
        reopened.save(key.as_str(), &Progress { checkpoint: 2 }),
        Err(SaveError::Conflict { current_revision: Some(current) }) if current == first.revision
    ));
    let second = reopened
        .overwrite(key.as_str(), &Progress { checkpoint: 2 })
        .unwrap();
    assert_eq!(second.revision.revision, first.revision.revision + 1);

    original.load::<Progress>(key.as_str()).unwrap();
    let third = original
        .save(key.as_str(), &Progress { checkpoint: 3 })
        .unwrap();
    assert!(matches!(
        reopened.overwrite(key.as_str(), &Progress { checkpoint: 4 }),
        Err(SaveError::Conflict { current_revision: Some(current) }) if current == third.revision
    ));
    assert_eq!(
        original.load::<Progress>(key.as_str()).unwrap().checkpoint,
        3
    );
}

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
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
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
fn blocking_file_save_does_not_deadlock_when_called_from_io_pool_workers() {
    use std::sync::{Arc, Barrier};

    let temp = tempfile::tempdir().unwrap();
    let pool = nara_app::tasks::io_pool();
    let workers = pool.thread_num().max(1);
    let barrier = Arc::new(Barrier::new(workers));
    let mut tasks = Vec::with_capacity(workers);
    for index in 0..workers {
        let dir = temp.path().to_path_buf();
        let barrier = Arc::clone(&barrier);
        tasks.push(pool.spawn(async move {
            barrier.wait();
            let store = Store::in_dir(&dir);
            let slot = format!("worker-{index}");
            let value = Progress {
                checkpoint: index as u16 + 1,
            };
            store.save(&slot, &value).unwrap();
            let loaded: Progress = store.load(&slot).unwrap();
            assert_eq!(loaded, value);
        }));
    }
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        for task in tasks {
            block_on(task);
        }
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("blocking file save deadlocked inside io_pool");
    waiter.join().unwrap();
}

#[cfg(unix)]
#[test]
fn in_dir_constructed_after_concurrent_create_still_syncs_parent_directory() {
    use std::sync::{Arc, atomic::AtomicUsize};

    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap().join("app");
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
    fn check<B: SaveBackend>(store: SaveStore<B>) {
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
