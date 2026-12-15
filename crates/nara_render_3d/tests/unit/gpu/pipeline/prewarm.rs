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
    assert_eq!(aux, [16, 12, 4, 8, 2]);
    assert_eq!(indirect, 28);
}
