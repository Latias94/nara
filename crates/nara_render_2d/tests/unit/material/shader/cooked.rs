use super::*;
#[cfg(feature = "shader-reflect")]
use crate::material::sprite_shader_format::encode;
use crate::material::{
    AlphaMode, BlendMode, MaterialDeclarationError, MaterialParameterLayout, MaterialParameterValue,
};
const SPRITE_INTERFACE: &[u8; 32] =
    include_bytes!(concat!(env!("OUT_DIR"), "/sprite_shader_fixture.blake3"));
fn sprite_material_declaration() -> Result<Material2dDeclaration, MaterialDeclarationError> {
    Material2dDeclaration::new(
        "fixture",
        1,
        AlphaMode::Blend(BlendMode::Straight),
        MaterialParameterLayout::packed(
            &[("color".into(), MaterialParameterValue::Vec4([1.; 4]))].into(),
        )?,
        vec![],
    )
}
#[cfg(feature = "shader-reflect")]
fn encode_fixture(source: &str) -> Option<Vec<u8>> {
    let proof = compile_proof(&sprite_material_declaration().unwrap(), source).unwrap();
    encode(
        source,
        &proof.stock_base,
        &proof.interface_digest,
        &proof.programs,
    )
}

const HOOK: &str = include_str!("../../../fixtures/sprite_hook.txt");
const FIXTURE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sprite_shader_fixture.ns2s"));

fn decode(bytes: &[u8]) -> Result<MaterialShaderArtifact, CookedSpriteShaderError> {
    decode_with_interface(
        &sprite_material_declaration().unwrap(),
        bytes,
        SPRITE_INTERFACE,
    )
}

#[test]
fn decodes_the_cooked_sprite_hook_and_abi() {
    let artifact = decode(FIXTURE).unwrap();
    assert_eq!(artifact.user_source(), HOOK);
    assert_eq!(artifact.interface_digest(), *SPRITE_INTERFACE);
    assert_eq!(
        artifact.digest(),
        *blake3::hash(artifact.source().as_bytes()).as_bytes()
    );
}

#[test]
fn rejects_bad_magic_version_and_reserved_bits() {
    let mut bytes = FIXTURE.to_vec();
    bytes[0] ^= 1;
    assert_eq!(decode(&bytes), Err(CookedSpriteShaderError::Header));
    bytes[0] = MAGIC[0];

    let next = VERSION + 1;
    bytes[4..6].copy_from_slice(&next.to_le_bytes());
    assert_eq!(decode(&bytes), Err(CookedSpriteShaderError::Version(next)));
    bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());

    bytes[7] = 1;
    assert_eq!(decode(&bytes), Err(CookedSpriteShaderError::Reserved));
}

#[test]
fn rejects_truncated_trailing_and_out_of_bounds_sources() {
    assert_eq!(
        decode(&FIXTURE[..HEADER_BYTES - 1]),
        Err(CookedSpriteShaderError::Header)
    );
    assert_eq!(
        decode(&FIXTURE[..FIXTURE.len() - 1]),
        Err(CookedSpriteShaderError::SourceLength)
    );
    let mut trailing = FIXTURE.to_vec();
    trailing.push(0);
    assert_eq!(
        decode(&trailing),
        Err(CookedSpriteShaderError::SourceLength)
    );

    let mut bytes = FIXTURE[..HEADER_BYTES].to_vec();
    bytes[8..12].copy_from_slice(&0_u32.to_le_bytes());
    assert_eq!(decode(&bytes), Err(CookedSpriteShaderError::SourceLength));

    let limit = u32::try_from(MAX_SHADER_SOURCE_BYTES).unwrap();
    bytes.resize(HEADER_BYTES + MAX_SHADER_SOURCE_BYTES + 1, b' ');
    bytes[8..12].copy_from_slice(&(limit + 1).to_le_bytes());
    assert_eq!(decode(&bytes), Err(CookedSpriteShaderError::SourceLength));

    bytes.pop();
    bytes[8..12].copy_from_slice(&limit.to_le_bytes());
    bytes[HEADER_BYTES..HEADER_BYTES + HOOK.len()].copy_from_slice(HOOK.as_bytes());
    assert!(matches!(
        decode(&bytes),
        Err(CookedSpriteShaderError::Shader(
            ShaderCompileError::SourceLimit(_)
        ))
    ));
}

#[test]
fn rejects_non_utf8_before_assembly() {
    let mut bytes = FIXTURE.to_vec();
    bytes[HEADER_BYTES] = 0xff;
    assert!(matches!(
        decode(&bytes),
        Err(CookedSpriteShaderError::Utf8(_))
    ));
}

#[test]
fn checks_each_fingerprint_in_header_order() {
    for (slot, expected) in [
        CookedSpriteShaderError::StockBase,
        CookedSpriteShaderError::InterfaceDigest,
        CookedSpriteShaderError::ProgramDigest("flat"),
        CookedSpriteShaderError::ProgramDigest("normal"),
        CookedSpriteShaderError::ProgramDigest("forward"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bytes = FIXTURE.to_vec();
        bytes[12 + slot * 32] ^= 1;
        assert_eq!(decode(&bytes), Err(expected));
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
fn cook_encoder_matches_the_stock_only_fixture() {
    assert_eq!(encode_fixture(HOOK).unwrap(), FIXTURE);
}

#[cfg(feature = "shader-reflect")]
#[test]
fn rejects_a_mismatched_stock_base_with_lf_and_crlf_hooks() {
    let lf = HOOK.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    for source in [&lf, &crlf] {
        let mut bytes = encode_fixture(source).unwrap();
        assert_eq!(decode(&bytes).unwrap().user_source(), source.as_str());
        bytes[12] ^= 1;
        assert_eq!(decode(&bytes), Err(CookedSpriteShaderError::StockBase));
    }
}

#[cfg(feature = "shader-reflect")]
fn with_matching_digests(source: &str) -> CookedSpriteShaderError {
    let declaration = sprite_material_declaration().unwrap();
    let programs = AssembledMaterialShaders::new(&declaration, source).unwrap();
    let bytes = encode(source, &STOCK_BASE, SPRITE_INTERFACE, &programs.digests()).unwrap();
    decode_with_interface(&declaration, &bytes, SPRITE_INTERFACE).unwrap_err()
}

#[cfg(feature = "shader-reflect")]
#[test]
fn revalidates_parse_types_uniformity_and_abi_with_matching_digests() {
    assert!(matches!(
        with_matching_digests("fn material_fragment("),
        CookedSpriteShaderError::Shader(ShaderCompileError::Parse(_))
    ));
    assert!(matches!(
        with_matching_digests(&format!("{HOOK}\nfn invalid_return() -> f32 {{}}")),
        CookedSpriteShaderError::Shader(ShaderCompileError::Validation(_))
    ));
    let divergent = "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
        if uv.x > 0.5 { return vec4f(dpdx(uv.x)); }
        return sampled * tint;
    }";
    assert!(matches!(
        with_matching_digests(divergent),
        CookedSpriteShaderError::Shader(ShaderCompileError::Validation(message))
            if message.contains("dpdx requires uniform")
    ));
    assert!(matches!(
        with_matching_digests(&format!("{HOOK}\noverride external_scale: f32 = 1.0;")),
        CookedSpriteShaderError::Shader(ShaderCompileError::Interface(_))
    ));
}

#[cfg(feature = "shader-reflect")]
#[test]
fn revalidates_the_normal_variant_with_matching_digests() {
    let collision = format!("{HOOK}\nfn fs_coverage_main() {{}}");
    assert!(matches!(
        with_matching_digests(&collision),
        CookedSpriteShaderError::Shader(ShaderCompileError::Parse(message))
            if message.contains("fs_coverage_main")
    ));
}
