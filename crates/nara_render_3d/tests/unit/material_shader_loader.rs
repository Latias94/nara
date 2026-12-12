use super::*;

#[test]
fn runtime_loads_nm3s_without_wesl() {
    use std::io::Cursor;

    use nara_asset::{
        RuntimeAssetSource,
        cooked::{NpakCompression, NpakEntryKind, NpakInput, write_npak},
        prepare_asset,
    };

    let shader = Material3dShaderAsset::from_compiled(
        nara_pbr_shader::compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
            None,
            nara_pbr_shader::Material3dOptions::default(),
        )
        .unwrap(),
    );
    let bytes = shader.encode_cooked().unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let mut archive = Cursor::new(Vec::new());
    write_npak(
        &mut archive,
        &[NpakInput::new(
            id,
            NpakEntryKind::Material3dShader,
            &bytes,
            NpakCompression::None,
        )],
    )
    .unwrap();
    let source = RuntimeAssetSource::from_npak_bytes(archive.into_inner()).unwrap();
    let loaded = prepare_asset(&source, id, &Material3dShaderLoader).unwrap();
    assert_eq!(
        loaded.value().compiled().digest(),
        shader.compiled().digest()
    );
}
