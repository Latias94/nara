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
    plan.collect(
        &entries,
        &target,
        |_, _| Err(Outcome::Unsupported),
        false,
        demand,
    );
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
    repeat.collect(
        &entries,
        &target,
        |_, _| Err(Outcome::Unsupported),
        false,
        demand,
    );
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

#[test]
fn invalid_and_unavailable_variants_are_deduplicated_across_views() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: Some([7; 32]),
        passes: PsoPassMask::MESH,
    };
    let custom = PsoManifestEntry {
        custom_shader: AssetProductRef::named(
            "ca6d2c60-9337-4da3-9fec-e65bb7c43824".parse().unwrap(),
            "missing",
        ),
        shader_digest: Some([9; 32]),
        ..entry
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let mut capacity = WarmCapacity::default();
    let mut queue = VecDeque::new();
    for _ in 0..2 {
        let mut plan = WarmPlan::default();
        for _ in 0..2 {
            plan.collect(
                &[entry, custom],
                &target,
                |_, _| Err(Outcome::Unsupported),
                false,
                Some(target.view()),
            );
        }
        plan.enqueue_into(&mut capacity, &mut queue);
    }
    assert_eq!(queue.len(), 1); // Shared stock fallback.
    let mut report = PsoPrewarmReport::default();
    capacity.add_unavailable(&mut report);
    assert_eq!(
        (
            report.planned,
            report.failed,
            report.unsupported,
            report.resident
        ),
        (2, 1, 1, 0)
    );
    assert_eq!(capacity.unavailable.len(), 2);
}

#[test]
fn delayed_shared_digest_only_resolves_the_requested_concrete_pass() {
    let shader =
        Material3dShaderAsset::from_cooked(include_bytes!("../../../fixtures/tint.nm3s")).unwrap();
    let entry = PsoManifestEntry {
        tier: shader.compiled().options().tier,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: AssetProductRef::named(
            "77777777-0000-4000-a000-000000000001".parse().unwrap(),
            "shader",
        ),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
    };
    let mut target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off, MsaaSamples::X4],
    };
    let mut capacity = WarmCapacity::default();
    let mut queue = VecDeque::new();
    let mut plan = WarmPlan::default();
    plan.collect(
        &[entry],
        &target,
        |_, _| Err(Outcome::Pending),
        false,
        Some(target.view()),
    );
    plan.enqueue_into(&mut capacity, &mut queue);
    assert_eq!(capacity.unavailable.len(), 2);
    for (samples, remaining) in [
        (MsaaSamples::Off, 1),
        (MsaaSamples::Off, 1),
        (MsaaSamples::X4, 0),
    ] {
        target.sample_counts = vec![samples];
        let mut plan = WarmPlan::default();
        plan.collect(
            &[entry],
            &target,
            |_, _| Ok(&shader),
            false,
            Some(target.view()),
        );
        plan.enqueue_into(&mut capacity, &mut queue);
        assert_eq!(capacity.unavailable.len(), remaining);
        assert_eq!(queue.len(), 4 - remaining);
    }
}
