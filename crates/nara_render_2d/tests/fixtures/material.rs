//! Reuse the build-validated flat, normal and forward programs without target reflection.
use super::Material2dAsset;
use nara_render_data::{
    AlphaMode, BlendMode, Material2dData, Material2dParameter, Material2dProof,
};

pub fn color(shader: nara_core::AssetId, color: [f32; 4]) -> Vec<u8> {
    let data = Material2dData::new(
        shader,
        AlphaMode::Blend(BlendMode::Straight),
        [("color".into(), Material2dParameter::Vec4(color))].into(),
        Default::default(),
    )
    .unwrap();
    with_proof(
        data,
        include_bytes!(concat!(env!("OUT_DIR"), "/sprite_shader_fixture.ns2s")),
    )
}

pub(super) fn with_proof(data: Material2dData, bytes: &[u8]) -> Vec<u8> {
    let declaration = Material2dAsset::from(data.clone()).declaration().unwrap();
    let ([stock_base, interface, flat, normal, forward], []) = bytes[12..172].as_chunks::<32>()
    else {
        panic!()
    };
    data.to_cooked(&Material2dProof {
        stock_base: *stock_base,
        interface_digest: *interface,
        programs: [*flat, *normal, *forward],
        declaration_digest: declaration.proof_digest(*interface),
    })
}
