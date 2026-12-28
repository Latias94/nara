#![cfg(all(feature = "write", not(target_family = "wasm")))]
use nara_asset_core::AssetProductRef;
use nara_asset_npak::cooked::*;
#[test]
fn tag_37_requires_raw_storage() {
    let id = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    let data = [0u8; 4096];
    let encode = |kind, compression| encode_npak(&[NpakInput::new(id, kind, &data, compression)]);
    let v = NpakEntryKind::Video;
    let bytes = encode(v, NpakCompression::None).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    assert_eq!(archive.read_kind(id, v).unwrap(), data);
    for codec in [NpakCompression::Lz4, NpakCompression::Zstd] {
        assert!(encode(v, codec).is_err());
        let mut bad = encode(NpakEntryKind::Raw, codec).unwrap();
        let at = u64::from_le_bytes(bad[10..18].try_into().unwrap()) as usize + 32;
        bad[at..at + 8].copy_from_slice(&37u64.to_le_bytes());
        assert!(NpakArchive::from_bytes(bad).is_err())
    }
    let d = AssetSegmentDescriptor {
        byte_len: bytes.len() as u64,
        digest: blake3::hash(&bytes),
        product_count: 1,
        dependencies: vec![],
    };
    let m = AssetBuildManifest::new(
        d,
        vec![],
        [(
            AssetProductRef::primary(id),
            AssetSegmentProduct {
                segment: SegmentId::BOOT,
                kind: v,
            },
        )]
        .into(),
    )
    .unwrap();
    assert_eq!(AssetBuildManifest::decode(&m.encode()).unwrap(), m)
}
