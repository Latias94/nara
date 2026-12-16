use nara_asset::model::MeshTopology;
use nara_pbr_shader::{MaterialLayoutTier, PsoAlphaMode};

use super::*;

#[test]
fn expands_auxiliary_variants_for_direct_and_indirect_draws() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH
            | PsoPassMask::DEPTH
            | PsoPassMask::SHADOW
            | PsoPassMask::OUTLINE
            | PsoPassMask::WIREFRAME,
    };
    let passes = expand(
        &entry,
        &PsoPrewarmTarget {
            color_formats: vec![wgpu::TextureFormat::Rgba16Float],
            sample_counts: vec![MsaaSamples::Off],
        },
        true,
        false,
        None,
    );
    let mut aux = [0; 5];
    let mut indirect = 0;
    for pass in passes {
        let (key, kind) = match pass {
            PassPipeline::Mesh(key, ..) => (key, 0),
            PassPipeline::Depth(key, ..) => (key, 1),
            PassPipeline::Shadow(key) => (key, 2),
            PassPipeline::Outline(key, ..) => (key, 3),
            PassPipeline::Wireframe(key, ..) => (key, 4),
            _ => unreachable!(),
        };
        assert!(!key.indirect || kind <= 2);
        aux[kind] += usize::from(key.has_aux);
        indirect += usize::from(key.indirect);
    }
    assert_eq!(aux, [64, 12, 4, 8, 2]);
    assert_eq!(indirect, 76);
}

#[test]
fn view_scoped_prewarm_keeps_only_the_requested_mesh_variant() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH,
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    for enabled in [false, true] {
        let demand = PsoPrewarmDemand {
            mrt: super::super::OpaqueMrt {
                normal: enabled,
                velocity: false,
            },
            indirect: enabled,
            cloud_shadow: enabled,
            ..Default::default()
        };
        let passes = expand(&entry, &target, true, false, Some(demand));
        assert_eq!(passes.len(), 1);
        let pass = *passes.iter().next().unwrap();
        let PassPipeline::Mesh(key, ..) = pass else {
            panic!()
        };
        assert!(!key.reflected && !key.dithered && !key.has_aux);
        assert_eq!(key.indirect, enabled);
        assert_eq!(pass.has_cloud(), enabled);
        assert_eq!(pass.mrt(), demand.mrt);
    }
}
