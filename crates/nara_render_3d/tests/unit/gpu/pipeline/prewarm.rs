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

#[test]
fn shadow_admission_is_independent_of_main_view_indirect_draws() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::SHADOW | PsoPassMask::DEPTH,
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    for (shadows, expected) in [
        (ShadowDemand::Disabled, 0),
        (ShadowDemand::Direct, 1),
        (ShadowDemand::Both, 2),
    ] {
        let passes = expand(
            &entry,
            &target,
            true,
            false,
            Some(PsoPrewarmDemand {
                indirect: true,
                shadows,
                ..Default::default()
            }),
        );
        assert_eq!(
            passes
                .iter()
                .filter(|pass| matches!(pass, PassPipeline::Shadow(..)))
                .count(),
            expected
        );
    }
    for supported in [false, true] {
        for indirect in [false, true] {
            let passes = expand(
                &entry,
                &target,
                supported,
                false,
                Some(PsoPrewarmDemand {
                    indirect,
                    ..Default::default()
                }),
            );
            assert_eq!(passes.len(), 2 + usize::from(supported));
            assert!(
                passes
                    .iter()
                    .any(|p| matches!(p, PassPipeline::Shadow(k) if !k.indirect))
            );
            assert_eq!(
                passes
                    .iter()
                    .any(|p| matches!(p, PassPipeline::Shadow(k) if k.indirect)),
                supported
            );
            assert!(passes.iter().any(
                |p| matches!(p, PassPipeline::Depth(k, ..) if k.indirect == (supported && indirect))
            ));
        }
    }
}

#[test]
fn warm_capacity_and_enqueue_deduplicate_and_keep_material_groups_contiguous() {
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let demand = Some(PsoPrewarmDemand::default());
    let entries = [
        PsoManifestEntry {
            tier: MaterialLayoutTier::LeanPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: false,
            uses_scene_color: false,
            custom_shader: None,
            shader_digest: None,
            passes: PsoPassMask::MESH | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
        },
        PsoManifestEntry {
            tier: MaterialLayoutTier::FullPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: true,
            uses_scene_color: true,
            custom_shader: None,
            shader_digest: None,
            passes: PsoPassMask::MESH | PsoPassMask::DEPTH,
        },
    ];
    let mut plan = WarmPlan::default();
    plan.collect(&entries, &target, |_| None, false, demand);
    let mut capacity = WarmCapacity::default();
    let mut queue = VecDeque::new();
    let added = plan.enqueue_into(&mut capacity, &mut queue);
    assert!(added >= 4);
    assert_eq!(queue.len(), added);
    assert_eq!(capacity.keys.len(), added);
    assert_eq!(
        capacity.depth,
        queue
            .iter()
            .filter(|(_, pass)| matches!(pass, PassPipeline::Depth(..) | PassPipeline::Motion(..)))
            .count()
    );
    // Passes sharing a MaterialPipelineKey must appear in a single contiguous run.
    let mut closed = HashSet::new();
    let mut current: Option<&MaterialPipelineKey> = None;
    for (key, _) in &queue {
        if current != Some(key) {
            if let Some(prev) = current {
                closed.insert(prev.clone());
            }
            assert!(!closed.contains(key), "material key split across queue");
            current = Some(key);
        }
    }
    // Re-enqueuing the same entries with the same WarmCapacity adds nothing.
    let mut repeat = WarmPlan::default();
    repeat.collect(&entries, &target, |_| None, false, demand);
    let before_depth = capacity.depth;
    assert_eq!(repeat.enqueue_into(&mut capacity, &mut queue), 0);
    assert_eq!(queue.len(), added);
    assert_eq!(capacity.depth, before_depth);
}

#[test]
fn outline_demand_filters_occlusion_variants() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::OUTLINE,
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let modes = |demand| {
        let mut out: Vec<bool> = expand(&entry, &target, false, false, demand)
            .into_iter()
            .filter_map(|pass| match pass {
                PassPipeline::Outline(_, _, occluded) => Some(occluded),
                _ => None,
            })
            .collect();
        out.sort_unstable();
        out
    };
    let mut all_modes = modes(None);
    assert_eq!(all_modes.len(), 16);
    all_modes.dedup();
    assert_eq!(all_modes, vec![false, true]);
    for (outline, expected) in [
        (OutlineDemand::None, vec![]),
        (OutlineDemand::Visible, vec![false]),
        (OutlineDemand::Occluded, vec![true]),
        (OutlineDemand::Both, vec![false, true]),
    ] {
        assert_eq!(
            modes(Some(PsoPrewarmDemand {
                outline,
                ..Default::default()
            })),
            expected
        );
    }
}
