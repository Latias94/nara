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
