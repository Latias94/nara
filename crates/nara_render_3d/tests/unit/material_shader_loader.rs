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

#[cfg(feature = "shader-reflect")]
#[test]
fn runtime_loads_nm3s_without_wesl() {
    let shader = Material3dShaderAsset::from_compiled(
        nara_pbr_shader::compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
            None,
            nara_pbr_shader::Material3dOptions::default(),
        )
        .unwrap(),
    );
    let (source, id) = nm3s_archive(&shader.encode_cooked().unwrap());
    let loaded = prepare_asset(&source, id, &Material3dShaderLoader).unwrap();
    assert_eq!(
        loaded.value().compiled().digest(),
        shader.compiled().digest()
    );
}

#[cfg(not(feature = "shader-reflect"))]
#[test]
fn runtime_requires_reflection_to_load_nm3s() {
    let (archive, id) = nm3s_archive(b"NM3S");
    let Err(nara_asset::AssetLoadError::Decode { source, .. }) =
        prepare_asset(&archive, id, &Material3dShaderLoader)
    else {
        panic!("expected an NM3S decode error");
    };
    assert!(matches!(
        source.downcast_ref::<Material3dShaderAssetError>(),
        Some(Material3dShaderAssetError::Shader(
            ShaderCompileError::RequiresShaderReflect,
        )),
    ));
}
