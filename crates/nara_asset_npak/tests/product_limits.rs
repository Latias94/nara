#![cfg(all(feature = "write", not(target_family = "wasm")))]
use nara_asset_core::AssetProductRef;
use nara_asset_npak::cooked::*;

#[test]
fn raw_and_compressed_product_limits_apply_at_write_and_directory_parse() {
    let id = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    let bytes = vec![0; 17 << 20];
    for reference in [
        AssetProductRef::primary(id),
        AssetProductRef::named(id, "extra").unwrap(),
    ] {
        for codec in [
            NpakCompression::None,
            #[cfg(feature = "cooked")]
            NpakCompression::Zstd,
        ] {
            let encode = |kind, len| {
                encode_npak(&[NpakInput::for_product(
                    reference,
                    kind,
                    &bytes[..len],
                    codec,
                )])
            };
            // Retag a real archive to exercise the reader independently of the writer.
            let mut archive = encode(NpakEntryKind::Raw, bytes.len()).unwrap();
            let toc = u64::from_le_bytes(archive[10..18].try_into().unwrap()) as usize;
            assert_eq!(archive[toc + 64], codec as u8);
            for kind in [NpakEntryKind::Gameplay, NpakEntryKind::AiBundle] {
                assert!(
                    matches!(encode(kind, bytes.len()), Err(NpakError::EntryTooLarge { reference: r }) if r == reference)
                );
                archive[toc + 32..toc + 40].copy_from_slice(&kind.to_wire().to_le_bytes());
                assert!(
                    matches!(NpakArchive::from_bytes(archive.clone()), Err(NpakError::EntryTooLarge { reference: r }) if r == reference)
                );
                let allowed = encode(kind, 16 << 20).unwrap();
                NpakArchive::from_bytes(allowed).unwrap();
            }
        }
    }
}
