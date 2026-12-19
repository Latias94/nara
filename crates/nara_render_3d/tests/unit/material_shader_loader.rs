use super::*;

use std::io::Cursor;

use nara_asset::{
    RuntimeAssetSource,
    cooked::{NpakCompression, NpakEntryKind, NpakInput, write_npak},
    prepare_asset,
};
use nara_core::AssetId;

fn nm3s_archive(bytes: &[u8]) -> (RuntimeAssetSource, AssetId) {
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let mut archive = Cursor::new(Vec::new());
    write_npak(
        &mut archive,
        &[NpakInput::new(
            id,
            NpakEntryKind::Material3dShader,
            bytes,
            NpakCompression::None,
        )],
    )
    .unwrap();
    (
        RuntimeAssetSource::from_npak_bytes(archive.into_inner()).unwrap(),
        id,
    )
}

#[test]
fn runtime_loads_nm3s_without_wesl() {
    let bytes = include_bytes!("../fixtures/tint.nm3s");
    let (source, id) = nm3s_archive(bytes);
    let loaded = prepare_asset(&source, id, &Material3dShaderLoader).unwrap();
    assert_eq!(loaded.value().encode_cooked().unwrap(), bytes);
}

#[test]
fn runtime_rejects_truncated_nm3s() {
    let (archive, id) = nm3s_archive(b"NM3S");
    let Err(nara_asset::AssetLoadError::Decode { source, .. }) =
        prepare_asset(&archive, id, &Material3dShaderLoader)
    else {
        panic!("expected an NM3S decode error");
    };
    assert!(matches!(
        source.downcast_ref::<Material3dShaderAssetError>(),
        Some(Material3dShaderAssetError::Format),
    ));
}
