use super::*;
use nara_asset::{
    cooked::{NpakCompression, NpakInput, encode_npak},
    model::MeshTopology,
};
use nara_pbr_shader::{MaterialLayoutTier, PsoPassMask};

#[test]
fn material_shader_resolves_resident_wesl_product_for_prewarm() {
    let bytes = include_bytes!("../../fixtures/tint.nm3s");
    let id = "77777777-0000-4000-a000-000000000001".parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let archive = encode_npak(&[NpakInput::new(
        id,
        NpakEntryKind::Material3dShader,
        bytes,
        NpakCompression::None,
    )])
    .unwrap();
    let source = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
    let digest = Material3dShaderAsset::from_cooked(bytes)
        .unwrap()
        .compiled()
        .digest();
    let row = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: Some(reference),
        shader_digest: Some(digest),
        passes: PsoPassMask::MESH,
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest(PsoManifest::new([row]).unwrap(), &source);
    let warm = pass.startup_prewarm.as_mut().unwrap();
    assert_eq!(warm.shader_counts(), (0, 1));
    assert_eq!(warm.inventory[&row.into()], [row]);
    warm.resolve_resident();
    assert_eq!(warm.shader_counts(), (1, 0));
    assert_eq!(warm.shaders[&reference].compiled().digest(), digest);
}
