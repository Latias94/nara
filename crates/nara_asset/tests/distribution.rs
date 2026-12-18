#![cfg(feature = "cooked-portable")]

use nara_asset::{
    AssetId, AssetProductRef,
    cooked::{
        DistributionError, DistributionRootV1, DistributionSection, PatchMode, PatchPolicy,
        SECTION_FLAG_REQUIRED,
    },
};

fn id(index: u8) -> AssetId {
    format!("0193f300-657f-7000-8000-{index:012}")
        .parse()
        .unwrap()
}

fn patch() -> DistributionRootV1 {
    DistributionRootV1 {
        optional_features: 1 << 63,
        manifest_digest: [2; 32],
        parent_build_id: [1; 32],
        patch_policy: Some(PatchPolicy {
            priority: 7,
            mode: PatchMode::Overlay,
        }),
        tombstones: [
            AssetProductRef::primary(id(2)),
            AssetProductRef::primary(id(3)),
        ]
        .into(),
        ..Default::default()
    }
}

#[test]
fn optional_labels_are_canonical_and_skippable() {
    let mut root = patch();
    root.set_label("locale:ja", vec![id(2)]).unwrap();
    root.set_label("boot", vec![id(3), id(1), id(3)]).unwrap();
    assert!(root.set_label("", vec![]).is_err());
    let mut bytes = root.encode().unwrap();
    let decoded = DistributionRootV1::decode(&bytes).unwrap();
    assert_eq!(decoded, root);
    assert_eq!(decoded.labels().collect::<Vec<_>>(), ["boot", "locale:ja"]);
    assert_eq!(decoded.assets_with_label("boot"), &[id(1), id(3)]);
    assert!(decoded.assets_with_label("missing").is_empty());
    let row = 104 + 2 * 24;
    assert_eq!(&bytes[row + 4..row + 8], &[0; 4]);
    bytes[row + 4] = 2;
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap(), patch());
    bytes[row + 4] = 0;
    bytes[row] = 99;
    assert_eq!(
        DistributionRootV1::decode(&bytes)
            .unwrap()
            .encode()
            .unwrap(),
        patch().encode().unwrap()
    );
}

#[test]
fn malformed_label_counts_and_duplicate_ids_are_rejected() {
    let mut root = DistributionRootV1::default();
    root.set_label("boot", vec![id(1), id(2)]).unwrap();
    let mut bytes = root.encode().unwrap();
    let end = bytes.len();
    bytes.copy_within(end - 32..end - 16, end - 16);
    assert!(DistributionRootV1::decode(&bytes).is_err());
    bytes[128..132].fill(255);
    assert!(DistributionRootV1::decode(&bytes).is_err());
}

#[test]
fn root_layout_round_trips_and_checks_parent() {
    let base = DistributionRootV1::default();
    let bytes = base.encode().unwrap();
    assert_eq!(bytes.len(), 104);
    assert_eq!(&bytes[..12], b"NDR1\x01\0\0\0h\0\0\0");
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap(), base);
    let root = patch();
    let bytes = root.encode().unwrap();
    assert_eq!(bytes.len(), 104 + 48 + 5 + 64);
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap(), root);
    root.verify_parent([1; 32]).unwrap();
    assert_eq!(
        root.verify_parent([2; 32]),
        Err(DistributionError::ParentMismatch)
    );
    for end in 0..bytes.len() {
        assert!(DistributionRootV1::decode(&bytes[..end]).is_err());
    }
}

#[test]
fn extensions_skip_only_bounded_optional_sections() {
    let mut root = patch();
    root.additional_sections.push(DistributionSection {
        kind: 99,
        flags: 0,
        bytes: vec![10, 20],
    });
    let mut bytes = root.encode().unwrap();
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap(), patch());
    assert!(DistributionRootV1::decode(&bytes[..bytes.len() - 1]).is_err());
    root.additional_sections[0].flags = SECTION_FLAG_REQUIRED;
    bytes[156..160].copy_from_slice(&SECTION_FLAG_REQUIRED.to_le_bytes());
    let error = DistributionError::UnsupportedRequiredSection {
        kind: 99,
        flags: SECTION_FLAG_REQUIRED,
    };
    assert_eq!(root.encode().unwrap_err(), error);
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap_err(), error);
    root.required_features = 8;
    bytes[12] = 8;
    let error = DistributionError::UnsupportedRequiredFeature(8);
    assert_eq!(root.encode().unwrap_err(), error);
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap_err(), error);
}

#[test]
fn newer_minor_is_compatible_but_required_row_semantics_cannot_change() {
    let mut bytes = patch().encode().unwrap();
    bytes[6..8].copy_from_slice(&12u16.to_le_bytes());
    assert_eq!(DistributionRootV1::decode(&bytes).unwrap(), patch());
    bytes[108..112].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        DistributionRootV1::decode(&bytes),
        Err(DistributionError::UnsupportedRequiredSection { kind: 4, flags: 3 })
    );
    bytes[108..112].fill(0);
    assert!(DistributionRootV1::decode(&bytes).is_err());
    bytes[108] = 1;
    bytes[4] = 2;
    assert!(DistributionRootV1::decode(&bytes).is_err());
}

#[test]
fn malformed_table_and_noncanonical_tombstones_fail_closed() {
    let bytes = patch().encode().unwrap();
    for (field, value) in [
        (96, 0),
        (96, u64::MAX),
        (112, 120),
        (136, 153),
        (144, u64::MAX),
    ] {
        let mut bad = bytes.clone();
        bad[field..field + 8].copy_from_slice(&value.to_le_bytes());
        assert!(DistributionRootV1::decode(&bad).is_err());
    }
    let mut duplicate = bytes.clone();
    duplicate.copy_within(157..189, 189);
    assert!(DistributionRootV1::decode(&duplicate).is_err());
    let mut reversed = bytes;
    reversed[157..].rotate_left(32);
    assert!(DistributionRootV1::decode(&reversed).is_err());
}

#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
mod mounts {
    use std::task::{Context, Poll, Waker};

    use super::*;
    use nara_asset::{
        AssetLoadError, AssetPath, AssetSourcePath, NpakEntryKind, OverlayAssetBackend,
        RuntimeAssetBackend, RuntimeAssetSource, SegmentCancellation,
        cooked::{NpakCompression, NpakInput, encode_npak_with_paths},
    };

    fn pack(items: &[(u8, &str, &[u8])]) -> RuntimeAssetSource {
        let inputs: Vec<_> = items
            .iter()
            .map(|&(key, _, bytes)| {
                NpakInput::new(id(key), NpakEntryKind::Raw, bytes, NpakCompression::None)
            })
            .collect();
        let paths: Vec<_> = items
            .iter()
            .map(|&(key, path, _)| (AssetSourcePath::new(path).unwrap(), id(key)))
            .collect();
        let refs: Vec<_> = paths.iter().map(|(path, id)| (path, *id)).collect();
        let bytes = encode_npak_with_paths(&inputs, &refs).unwrap();
        RuntimeAssetSource::from_npak_bytes(bytes).unwrap()
    }

    #[test]
    fn auxiliary_tombstones_leave_the_primary_visible_and_a_later_tie_can_restore() {
        let key = AssetProductRef::named(id(1), "thumbnail").unwrap();
        let product = |bytes: &[u8]| {
            let entry =
                NpakInput::for_product(key, NpakEntryKind::Raw, bytes, NpakCompression::None);
            let bytes = encode_npak_with_paths(&[entry], &[]).unwrap();
            RuntimeAssetSource::from_npak_bytes(bytes).unwrap()
        };
        let policy = PatchPolicy {
            mode: PatchMode::Overlay,
            priority: 1,
        };
        let mut mount = OverlayAssetBackend::new(product(b"old"), [1; 32]);
        mount.mount_layer(pack(&[(1, "player.png", b"primary")]), policy, [key].into());
        let path = AssetPath::new("player.png").unwrap();
        assert_eq!(mount.resolve_path(&path), Some(id(1)));
        assert_eq!(mount.read_asset(id(1), None).unwrap(), b"primary");
        assert!(matches!(
            mount.read_product(key, None),
            Err(AssetLoadError::NotFound { reference }) if reference == key
        ));
        mount.mount_layer(product(b"new"), policy, Default::default());
        assert_eq!(mount.read_product(key, None).unwrap().bytes, b"new");
        assert_eq!(mount.resolve_path(&path), Some(id(1)));
    }

    #[test]
    fn patch_priority_deletions_and_full_snapshot_boundaries() {
        let base = pack(&[
            (1, "player.png", b"base"),
            (2, "obsolete_shop.png", b"deleted"),
            (4, "tree.png", b"tree"),
        ]);
        let mut mount = OverlayAssetBackend::new(base, [1; 32]);
        let player = AssetPath::new("player.png").unwrap();
        let shop = AssetPath::new("obsolete_shop.png").unwrap();
        assert_eq!(mount.resolve_path(&shop), Some(id(2)));
        let source = pack(&[(1, "player.png", b"patched")]);
        let mut wrong = patch();
        wrong.parent_build_id = [8; 32];
        assert_eq!(
            mount.mount_patch(source.clone(), wrong),
            Err(DistributionError::ParentMismatch)
        );
        mount.mount_patch(source, patch()).unwrap();
        mount.mount_layer(
            pack(&[(1, "player.png", b"lower")]),
            PatchPolicy {
                mode: PatchMode::Overlay,
                priority: 2,
            },
            Default::default(),
        );
        assert_eq!(mount.resolve_path(&player), Some(id(1)));
        assert_eq!(mount.read_asset(id(1), None).unwrap(), b"patched");
        assert_eq!(mount.resolve_path(&shop), None);
        let deleted = AssetProductRef::primary(id(2));
        assert!(matches!(
            mount.read_product(deleted, None),
            Err(AssetLoadError::NotFound { reference }) if reference == deleted
        ));
        let cancel = SegmentCancellation::default();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            mount.request(deleted, &cancel).as_mut().poll(&mut cx),
            Poll::Ready(Err(AssetLoadError::NotFound { reference })) if reference == deleted
        ));
        assert!(mount.read_resident(deleted, None).is_err());
        assert!(!mount.is_resident(deleted, None));
        assert!(mount.product_kind(deleted).is_err());
        assert_eq!(mount.read_asset(id(4), None).unwrap(), b"tree");
        mount.mount_layer(
            pack(&[(5, "player.png", b"replacement")]),
            PatchPolicy {
                mode: PatchMode::FullSnapshot,
                priority: 8,
            },
            Default::default(),
        );
        assert_eq!(mount.resolve_path(&player), Some(id(5)));
        assert!(mount.read_asset(id(4), None).is_err());
    }
}
