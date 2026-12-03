use bevy_ecs::component::Component;
use nara_reflect::Schema;

use super::{MemorySaveBackend, SaveBackend, SaveCopy, SaveError, SaveSlotName, SaveStore};

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.Progress", version = 1)]
struct Progress {
    checkpoint: u16,
}

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.Progress", version = 2)]
struct ProgressV2 {
    checkpoint: u16,
    finished: bool,
}

#[test]
fn memory_store_round_trips_and_recovers_the_previous_copy() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let name = "Best-01_A";
    let slot = SaveSlotName::new(name).unwrap();
    let first = Progress { checkpoint: 263 };
    let second = Progress { checkpoint: 264 };
    assert!(matches!(
        store.load::<Progress>(name),
        Err(SaveError::NotFound(_))
    ));
    store.save(name, &first).unwrap();
    let first_bytes = store.backend().read(slot, SaveCopy::Primary).unwrap();
    assert_eq!(&first_bytes[..4], b"NSAV");
    assert_eq!(store.load::<Progress>(name).unwrap(), first);

    store.save(name, &second).unwrap();
    let loaded = store.load_with_backup::<Progress>(name).unwrap();
    assert_eq!(loaded.value, second);
    assert!(!loaded.recovered);
    assert_eq!(
        store.backend().read(slot, SaveCopy::Backup).unwrap(),
        first_bytes
    );

    let mut corrupt = store.backend().read(slot, SaveCopy::Primary).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    store
        .backend()
        .write_atomic(slot, SaveCopy::Primary, &corrupt)
        .unwrap();
    assert!(matches!(
        store.load::<Progress>(name),
        Err(SaveError::Corrupt { .. })
    ));
    let recovered = store.load_with_backup::<Progress>(name).unwrap();
    assert!(recovered.recovered);
    assert_eq!(recovered.value, first);
    assert_eq!(
        store.backend().read(slot, SaveCopy::Primary).unwrap(),
        corrupt
    );

    store.save(name, &second).unwrap();
    assert_eq!(
        store.backend().read(slot, SaveCopy::Backup).unwrap(),
        first_bytes
    );
}

#[test]
fn memory_store_migrates_and_requires_an_explicit_save() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let value = Progress { checkpoint: 13 };
    store.save("slot", &value).unwrap();
    let migrated = store
        .load_with_migration("slot", |version, payload| {
            assert_eq!(version, 1);
            Ok(ProgressV2 {
                checkpoint: Progress::decode_postcard(payload)?.checkpoint,
                finished: false,
            })
        })
        .unwrap();
    assert_eq!(
        migrated,
        ProgressV2 {
            checkpoint: 13,
            finished: false
        }
    );
    assert_eq!(store.load::<Progress>("slot").unwrap(), value);

    store.save("slot", &migrated).unwrap();
    assert_eq!(
        store
            .load_with_migration::<ProgressV2>("slot", |_, _| panic!("current version"))
            .unwrap(),
        migrated
    );
}

#[test]
fn memory_store_delete_removes_both_copies_and_can_be_retried() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let slot = SaveSlotName::new("progress").unwrap();
    store.save("progress", &Progress { checkpoint: 1 }).unwrap();
    store.save("progress", &Progress { checkpoint: 2 }).unwrap();
    store.save("other", &Progress { checkpoint: 3 }).unwrap();
    store.backend().remove(slot, SaveCopy::Primary).unwrap();
    assert!(
        store
            .load_with_backup::<Progress>("progress")
            .unwrap()
            .recovered
    );
    store.save("progress", &Progress { checkpoint: 2 }).unwrap();

    store.delete("progress").unwrap();
    store.delete("progress").unwrap();
    assert!(matches!(
        store.load_with_backup::<Progress>("progress"),
        Err(SaveError::NotFound(_))
    ));
    assert_eq!(store.load::<Progress>("other").unwrap().checkpoint, 3);
}

#[test]
fn memory_store_rejects_nonportable_slots() {
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    for slot in [
        "", ".", "../slot", r"..\slot", "C:slot", "slot ", "槽", "aux", "COM9", "slot.bak",
    ] {
        assert!(matches!(
            SaveSlotName::new(slot),
            Err(SaveError::InvalidSlot(_))
        ));
        assert!(matches!(
            store.save(slot, &Progress { checkpoint: 1 }),
            Err(SaveError::InvalidSlot(_))
        ));
        assert!(matches!(
            store.load::<Progress>(slot),
            Err(SaveError::InvalidSlot(_))
        ));
        assert!(matches!(store.delete(slot), Err(SaveError::InvalidSlot(_))));
    }
}

#[test]
fn slot_names_leave_room_for_the_backup_suffix() {
    let longest = "a".repeat(246);
    let slot = SaveSlotName::new(&longest).unwrap();
    assert_eq!(SaveCopy::Backup.file_name(slot).len(), 255);

    let too_long = "a".repeat(247);
    assert!(matches!(
        SaveSlotName::new(&too_long),
        Err(SaveError::InvalidSlot(slot)) if slot == too_long
    ));
}
