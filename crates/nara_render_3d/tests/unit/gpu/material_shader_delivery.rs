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
        NpakEntryKind::Shader3d,
        bytes,
        NpakCompression::None,
    )])
    .unwrap();
    let source = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
    let digest = Shader3dAsset::from_cooked(bytes)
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
    assert_eq!(warm.shaders[&digest].compiled().digest(), digest);
}

#[test]
fn prewarm_plans_shadow_cull_oit_and_msaa_surface_resolves() {
    let opaque = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH | PsoPassMask::SHADOW,
    };
    let transparent = PsoManifestEntry {
        alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Straight),
        passes: PsoPassMask::MESH,
        ..opaque
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([opaque, transparent]).unwrap(), []);
    let format = wgpu::TextureFormat::Rgba16Float;
    let mut demand = PsoPrewarmDemand::default();
    demand.mrt.normal = true;
    pass.queue_background_pso_view(format, MsaaSamples::X4, Default::default());
    let warm = pass.startup_prewarm.as_ref().unwrap();
    assert!(
        !warm
            .background
            .auxiliary
            .borrow()
            .iter()
            .any(|key| matches!(key, Auxiliary::SurfaceResolve(_)))
    );
    for samples in [MsaaSamples::Off, MsaaSamples::X4, MsaaSamples::X4] {
        for entry in [opaque, transparent] {
            pass.queue_startup_pso_material(format, samples, demand, entry);
        }
        let warm = pass.startup_prewarm.as_ref().unwrap();
        let steps = warm.critical.auxiliary.borrow();
        assert_eq!(steps.len(), if samples == MsaaSamples::Off { 4 } else { 7 });
        for stage in [
            ShadowCullStage::Clear,
            ShadowCullStage::Cull,
            ShadowCullStage::Finalize,
        ] {
            assert!(steps.contains(&Auxiliary::ShadowCull(stage)));
        }
        assert!(steps.contains(&Auxiliary::OitComposite(format, samples.count())));
        for output in [SurfaceReplay::Reflectance, SurfaceReplay::Normals] {
            assert_eq!(
                steps.contains(&Auxiliary::SurfaceResolve(output)),
                samples == MsaaSamples::X4
            );
        }
    }
}
