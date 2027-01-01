use super::*;
use nara_asset::model::MeshTopology;
use nara_pbr_shader::{MaterialLayoutTier, PsoAlphaMode};

#[test]
fn manifest_and_incremental_inventories_only_expand_stock_lean_meshes() {
    let stock = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH | PsoPassMask::DEPTH,
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off, MsaaSamples::X4],
    };
    let lean = PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        ..stock
    };
    let missing = PsoManifestEntry {
        custom_shader: Some(AssetProductRef::primary(
            "77777777-0000-4000-a000-000000000001".parse().unwrap(),
        )),
        shader_digest: Some([1; 32]),
        double_sided: true,
        ..lean
    };
    let mtoon = PsoManifestEntry {
        tier: MaterialLayoutTier::MToon,
        ..stock
    };
    for supported in [false, true] {
        for (entry, tier2, eligible) in [
            (stock, false, true),
            (lean, false, true),
            (stock, true, false),
            (mtoon, false, false),
            (missing, false, false),
        ] {
            let plan = || {
                let mut plan = WarmPlan::default();
                plan.collect(
                    &[entry],
                    &target,
                    |_, _| Err(Outcome::Unsupported),
                    false,
                    Some(target.view().tier2(tier2)),
                );
                plan.with_bindless_stock(supported)
            };
            let groups = plan().finish(&mut WarmCapacity::default());
            let mut queue = VecDeque::new();
            let mut capacity = WarmCapacity::default();
            let added = plan().enqueue_into(&mut capacity, &mut queue);
            assert_eq!(added, 4 + 2 * usize::from(supported && eligible));
            assert_eq!(
                added,
                groups.values().map(|g| g.passes.len()).sum::<usize>()
            );
            assert_eq!(plan().enqueue_into(&mut capacity, &mut queue), 0);
            for (key, pass) in queue {
                assert!(groups[&key].passes.contains(&pass));
                if key.bindless {
                    assert!(matches!(pass, PassPipeline::Mesh(..)));
                    assert_eq!(key.tier, MaterialLayoutTier::LeanPbr);
                }
            }
        }
    }
}

#[test]
fn bindless_only_splits_passes_with_a_material_group() {
    let stock = MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false);
    let bindless = MaterialPipelineKey {
        bindless: true,
        ..stock.clone()
    };
    for alpha in [PsoAlphaMode::Opaque, PsoAlphaMode::Mask] {
        let mesh = MeshPipeline {
            topology: wgpu::PrimitiveTopology::TriangleList,
            alpha,
            dithered: false,
            reflected: false,
            double_sided: false,
            indirect: false,
            stream: Default::default(),
            has_aux: false,
        };
        for pass in [
            PassPipeline::Depth(mesh, MsaaSamples::Off, false),
            PassPipeline::Shadow(mesh),
            PassPipeline::Motion(mesh, MsaaSamples::Off, false),
            PassPipeline::Outline(mesh, MsaaSamples::Off, false),
        ] {
            assert_eq!(
                stock.clone().physical(pass) != bindless.clone().physical(pass),
                alpha == PsoAlphaMode::Mask,
            );
        }
    }
}
