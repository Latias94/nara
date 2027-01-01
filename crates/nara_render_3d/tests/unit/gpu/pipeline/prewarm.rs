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
        Default::default(),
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
    // Shadows now also cover independent solid and dithered casters.
    assert_eq!(aux, [64, 12, 8, 8, 2]);
    assert_eq!(indirect, 80);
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
        let passes = expand(
            &entry,
            &target,
            true,
            false,
            Some(demand),
            Default::default(),
        );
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
fn selective_prewarm_requires_explicit_unforced_gi() {
    use crate::{PbrSpecialization as Spec, PbrSpecializationPolicy::SelectiveLighting};
    let row = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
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
    for (demand, expected) in [
        (None, Spec::FOG),
        (Some(target.view().gi(true)), Spec::FOG.with(Spec::GI, true)),
    ] {
        let passes = expand(
            &row,
            &target,
            false,
            false,
            demand,
            SelectiveLighting(Spec::FOG),
        );
        assert!(!passes.is_empty());
        for pass in passes {
            assert_eq!(pass.specialization(), expected);
        }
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
            Default::default(),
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
                Default::default(),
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
        capacity.keys.iter().filter(|key| is_depth(key)).count(),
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
    let before_depth = capacity.keys.iter().filter(|key| is_depth(key)).count();
    assert_eq!(repeat.enqueue_into(&mut capacity, &mut queue), 0);
    assert_eq!(queue.len(), added);
    assert_eq!(
        capacity.keys.iter().filter(|key| is_depth(key)).count(),
        before_depth
    );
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
        let mut out: Vec<bool> = expand(&entry, &target, false, false, demand, Default::default())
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
    let shader = Shader3dAsset::from_cooked(include_bytes!("../../../fixtures/tint.nm3s")).unwrap();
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
        |_, _| Err(Outcome::WaitingAssets),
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

fn resolved_keys(
    passes: PsoPassMask,
    layers: &[bool],
) -> VecDeque<(MaterialPipelineKey, PassPipeline)> {
    let shader = Shader3dAsset::from_cooked(include_bytes!("../../../fixtures/tint.nm3s")).unwrap();
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let mut plan = WarmPlan::default();
    for (index, &tier2) in layers.iter().enumerate() {
        let row = PsoManifestEntry {
            tier: MaterialLayoutTier::FullPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: false,
            uses_scene_color: false,
            custom_shader: AssetProductRef::named(
                "77777777-0000-4000-a000-000000000001".parse().unwrap(),
                &format!("alias{index}"),
            ),
            shader_digest: Some(shader.compiled().digest()),
            passes,
        };
        plan.collect(
            &[row],
            &target,
            |_, _| {
                if index + 1 == layers.len() {
                    Ok(&shader)
                } else {
                    Err(Outcome::WaitingAssets)
                }
            },
            false,
            Some(target.view().tier2(tier2)),
        );
    }
    let mut queue = VecDeque::new();
    let mut capacity = WarmCapacity::default();
    plan.enqueue_into(&mut capacity, &mut queue);
    assert!(capacity.unavailable.is_empty());
    queue
}

#[test]
fn resident_custom_mesh_has_no_redundant_stock_key() {
    let keys = resolved_keys(PsoPassMask::MESH, &[false]);
    assert_eq!(keys.len(), 1);
    assert!(keys[0].0.custom.is_some());
}

#[test]
fn pending_alias_then_resident_does_not_duplicate_stock() {
    let keys = resolved_keys(PsoPassMask::MESH | PsoPassMask::DEPTH, &[false, false]);
    assert_eq!(keys.len(), 2);
    assert_eq!(
        keys.iter().filter(|(key, _)| key.custom.is_none()).count(),
        1
    );
}

#[test]
fn hookless_full_without_layers_uses_lean_stock() {
    let keys = resolved_keys(PsoPassMask::DEPTH | PsoPassMask::SHADOW, &[false]);
    assert_eq!(keys.len(), 2);
    assert!(
        keys.iter().all(|(key, _)| *key
            == MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false))
    );
}

#[test]
fn hookless_full_preserves_both_physical_tiers() {
    for layers in [[false, true], [true, false]] {
        let keys = resolved_keys(PsoPassMask::DEPTH | PsoPassMask::SHADOW, &layers);
        assert_eq!(keys.len(), 4);
        for tier2 in layers {
            let stock = MaterialPipelineKey::stock(MaterialLayoutTier::FullPbr, true, tier2);
            assert_eq!(keys.iter().filter(|(key, _)| *key == stock).count(), 2);
        }
    }
}

#[test]
fn lean_fallback_and_stock_share_non_sky_keys() {
    use MaterialLayoutTier::*;
    for cloud in [false, true] {
        let normal = MaterialPipelineKey::stock(LeanPbr, false, false);
        let fallback = MaterialPipelineKey::stock(LeanPbr, true, false);
        assert!(normal == fallback && !fallback.fallback);
        assert_eq!(
            super::super::stock_source(LeanPbr, true, false, cloud, false),
            super::super::stock_source(LeanPbr, false, false, cloud, false)
        );
        assert!(MaterialPipelineKey::stock(UnlitCustom, true, false).fallback);
    }
}

#[test]
fn full_transmission_shadow_keeps_distinct_coverage() {
    let full = MaterialLayoutTier::FullPbr;
    let stock = MaterialPipelineKey::stock(full, false, true);
    let fallback = MaterialPipelineKey::stock(full, true, true);
    assert!(!stock.fallback && fallback.fallback);
    for cloud in [false, true] {
        let source = |fallback| super::super::stock_source(full, fallback, false, cloud, false);
        let shadow = |src: &'static str| {
            src.split_once("fn fs_shadow_mask")
                .unwrap()
                .1
                .split_once("fn ")
                .unwrap()
                .0
        };
        assert!(shadow(source(false)).contains("transmission"));
        assert!(!shadow(source(true)).contains("transmission"));
    }
}

#[test]
fn mtoon_outline_manifest_entry_expands_mtoon_outline_with_cloud_and_indirect_variants() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::MToon,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: true,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: Some(stock_shader_digest(MaterialLayoutTier::MToon)),
        passes: PsoPassMask::MESH | PsoPassMask::MTOON_OUTLINE,
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let passes = expand(
        &entry,
        &target,
        true,
        false,
        Some(PsoPrewarmDemand {
            cloud_shadow: true,
            indirect: true,
            ..Default::default()
        }),
        Default::default(),
    );
    assert_eq!(passes.len(), 2);
    assert!(passes.iter().any(|p| matches!(
        p,
        PassPipeline::MToonOutline(
            key,
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            DrawLayer::Opaque,
            true,
        ) if !key.double_sided && key.indirect
    )));
    assert!(passes.iter().any(|p| matches!(
        p,
        PassPipeline::Mesh(
            key,
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            DrawLayer::Opaque,
            spec,
            _,
            true,
        ) if key.indirect && *spec == super::super::PbrSpecialization::default()
    )));
}

#[test]
fn mtoon_blend_manifest_entry_expands_transparent_and_z_write_layers() {
    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::MToon,
        alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Straight),
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: Some(stock_shader_digest(MaterialLayoutTier::MToon)),
        passes: PsoPassMask::MESH | PsoPassMask::MTOON_OUTLINE,
    };
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let passes = expand(
        &entry,
        &target,
        true,
        false,
        Some(PsoPrewarmDemand {
            indirect: true,
            ..Default::default()
        }),
        Default::default(),
    );
    assert!(passes.iter().any(|p| matches!(
        p,
        PassPipeline::Mesh(
            key,
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            DrawLayer::Transparent,
            ..
        ) if !key.indirect
    )));
    assert!(passes.iter().any(|p| matches!(
        p,
        PassPipeline::Mesh(
            key,
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            DrawLayer::TransparentWithZWrite,
            ..
        ) if !key.indirect
    )));
    assert!(passes.iter().any(|p| matches!(
        p,
        PassPipeline::MToonOutline(
            key,
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            DrawLayer::Transparent,
            false,
        ) if !key.indirect
    )));
    assert!(passes.iter().any(|p| matches!(
        p,
        PassPipeline::MToonOutline(
            key,
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            DrawLayer::TransparentWithZWrite,
            false,
        ) if !key.indirect
    )));
}

fn mesh_row(
    alpha: PsoAlphaMode,
    tier: MaterialLayoutTier,
    passes: PsoPassMask,
) -> PsoManifestEntry {
    PsoManifestEntry {
        alpha,
        tier,
        passes,
        topology: MeshTopology::TriangleList,
        double_sided: true,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
    }
}

#[test]
fn exact_prewarm_covers_recording_and_material_requests() {
    use super::super::{MeshPsoDemand, OpaqueMrt, PbrSpecializationPolicy};
    use MaterialLayoutTier::{FullPbr, LeanPbr, MToon};
    use PsoAlphaMode::{Blend, Mask, Opaque};
    use PsoPassMask as Pass;
    let format = wgpu::TextureFormat::Rgba16Float;
    let off = MsaaSamples::Off;
    let target = PsoPrewarmTarget {
        color_formats: vec![format],
        sample_counts: vec![off],
    };
    let blend = Blend(nara_asset::BlendMode::Straight);
    let policy = PbrSpecializationPolicy::FineGrained;
    for (alpha, tier, transmission) in [
        (Opaque, LeanPbr, false),
        (Mask, FullPbr, false),
        (blend, LeanPbr, false),
        (Opaque, FullPbr, true),
        (Opaque, MToon, false),
        (blend, MToon, false),
    ] {
        for bits in 0..64 {
            let indirect = bits & 1 != 0 && alpha != blend && !transmission;
            let reflected = bits & 2 != 0;
            let view_reflected = bits & 4 != 0;
            let occluded = bits & 8 != 0;
            let mrt = OpaqueMrt {
                normal: bits & 16 != 0,
                velocity: bits & 32 != 0,
            };
            let view = PsoPrewarmDemand {
                reflected,
                view_reflected,
                indirect,
                mrt,
                dithered: indirect || occluded,
                has_aux: true,
                cloud_shadow: true,
                outline: if occluded {
                    OutlineDemand::Occluded
                } else {
                    OutlineDemand::Visible
                },
                shadows: if indirect {
                    ShadowDemand::Both
                } else {
                    ShadowDemand::Direct
                },
                ..target.view().gi(true).tier2(tier == FullPbr)
            };
            let check = |mask, pass, wireframe, z_write| {
                let mut row = mesh_row(alpha, tier, mask);
                row.uses_scene_color = transmission;
                let input = MeshPsoDemand {
                    pass,
                    wireframe,
                    occluded,
                    transmission,
                    view_reflected,
                    transparent_with_z_write: z_write,
                    cloud: true,
                    indirect_lod_dither: indirect,
                    mesh: MeshPipeline {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        alpha,
                        reflected,
                        indirect,
                        double_sided: true,
                        stream: crate::gpu::pipeline::VertexStream::Rest,
                        has_aux: true,
                        dithered: occluded,
                    },
                };
                let live = input.resolve(transmission);
                let shadow = matches!(pass, DrawPass::Shadow);
                assert_eq!(live.key.reflected, reflected ^ (view_reflected && !shadow));
                assert_eq!(
                    live.key.alpha,
                    if shadow && transmission { Mask } else { alpha }
                );
                assert_eq!(
                    live.key.dithered,
                    occluded || (live.key.indirect && !shadow)
                );
                let demand = PsoPrewarmDemand {
                    wireframe,
                    dithered: if wireframe || matches!(pass, DrawPass::Outline(_)) {
                        occluded
                    } else {
                        view.dithered
                    },
                    ..view
                };
                let warm = expand(&row, &target, true, transmission, Some(demand), policy);
                let recorded = live.primary.specialized(view.specialization).for_tier(tier);
                assert!(
                    warm.contains(&recorded),
                    "draw missing for {row:?}, {demand:?}"
                );
                let mut requests = HashSet::new();
                live.visit(view.specialization, None, |pass| {
                    requests.insert(pass.for_tier(tier));
                });
                assert!(
                    requests.contains(&recorded) && requests.is_subset(&warm),
                    "request missing for {row:?}, {demand:?}"
                );
            };
            check(Pass::OUTLINE, DrawPass::Outline(off), false, false);
            check(
                Pass::WIREFRAME,
                DrawPass::Wireframe(format, off),
                true,
                false,
            );
            if alpha != blend {
                check(Pass::SHADOW, DrawPass::Shadow, false, false);
                check(Pass::WIREFRAME, DrawPass::Depth(off, true), true, false);
                if !transmission {
                    check(Pass::DEPTH, DrawPass::Depth(off, false), false, false);
                }
            }
            let scene = DrawPass::Scene(
                format,
                off,
                if alpha == blend {
                    OpaqueMrt::COLOR
                } else {
                    mrt
                },
            );
            check(Pass::MESH, scene, false, false);
            if alpha == blend {
                check(Pass::MESH, DrawPass::Oit, false, false);
            }
            if tier == MToon {
                if alpha == blend {
                    check(Pass::MESH, scene, false, true);
                    for layer in [
                        DrawLayer::Transparent,
                        DrawLayer::TransparentWithZWrite,
                        DrawLayer::Oit,
                    ] {
                        let color = if layer == DrawLayer::Oit {
                            crate::gpu::oit::ACCUM_FORMAT
                        } else {
                            format
                        };
                        check(
                            Pass::MTOON_OUTLINE,
                            DrawPass::MToonOutline(color, off, layer),
                            false,
                            layer == DrawLayer::TransparentWithZWrite,
                        );
                    }
                } else {
                    check(
                        Pass::MTOON_OUTLINE,
                        DrawPass::MToonOutline(format, off, DrawLayer::Opaque),
                        false,
                        false,
                    );
                }
            }
        }
    }
}

#[test]
fn exact_prewarm_only_adds_documented_fallbacks() {
    use MaterialLayoutTier::{LeanPbr, MToon};
    use PsoAlphaMode::{Blend, Mask, Opaque};
    use PsoPassMask as Pass;
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let blend = Blend(nara_asset::BlendMode::Premultiplied);
    let view = PsoPrewarmDemand {
        indirect: true,
        cloud_shadow: true,
        has_aux: true,
        view_reflected: true,
        dithered: true,
        outline: OutlineDemand::Visible,
        ..target.view()
    };
    for (row, expected) in [
        (mesh_row(Opaque, LeanPbr, Pass::MESH), 1),
        (
            mesh_row(Mask, LeanPbr, Pass::MESH | Pass::OUTLINE | Pass::DEPTH),
            3,
        ),
        (mesh_row(Opaque, MToon, Pass::MESH | Pass::MTOON_OUTLINE), 2),
        // Sorted and OIT, plus the distinct sorted Z-write mode for MToon.
        (mesh_row(blend, LeanPbr, Pass::MESH), 2),
        (mesh_row(blend, MToon, Pass::MESH | Pass::MTOON_OUTLINE), 6),
        // A dithered view admits solid and dithered casters, each direct or indirect.
        (mesh_row(Mask, LeanPbr, Pass::SHADOW), 4),
    ] {
        let warm = expand(&row, &target, true, false, Some(view), Default::default());
        assert_eq!(warm.len(), expected, "{row:?}");
    }
}

impl Pipelines {
    pub(in crate::gpu) fn assert_physical_reservations(
        &mut self,
        colors: u32,
        samples: MsaaSamples,
    ) {
        let keys = self.reserved.keys.clone();
        for key in &keys {
            self.check(key.0, &key.1, None).unwrap();
            assert!(self.is_resident(key, 0));
        }
        if colors == 2 {
            assert!(keys.iter().any(|key| matches!(key.0,PassPipeline::Mesh(_,_,MsaaSamples::Off,_,_,mrt,_) if mrt.velocity && !mrt.normal)));
            assert!(keys.iter().any(|key| matches!(
                key.0,
                PassPipeline::SurfaceReplay(
                    _,
                    _,
                    crate::gpu::reflectance::SurfaceReplay::Normals,
                    _
                )
            )));
        }
        if samples == MsaaSamples::X4 {
            assert!(
                keys.iter()
                    .any(|key| matches!(key.0, PassPipeline::Mesh(_, _, MsaaSamples::Off, ..)))
            );
            assert!(keys.iter().all(|key| key.0.targets().0 == MsaaSamples::Off));
        }
    }
}

#[test]
fn budgeted_prewarm_orders_manifest_targets_and_recovery_identically() {
    use nara_render_core::gpu::PsoPrewarmQueue;
    let mut keys = Vec::new();
    for tier in [MaterialLayoutTier::FullPbr, MaterialLayoutTier::LeanPbr] {
        let key = MaterialPipelineKey::stock(tier, false, true);
        for format in [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Bgra8Unorm,
        ] {
            for atmosphere in [true, false] {
                keys.push(PipelineKey(
                    PassPipeline::Sky(
                        format,
                        MsaaSamples::Off,
                        atmosphere,
                        super::super::OpaqueMrt::COLOR,
                    ),
                    key.clone(),
                ));
            }
        }
    }
    let mut expected = VecDeque::new();
    for round in 0..8 {
        keys.rotate_left(1);
        let mut plan = WarmPlan::default();
        let mut targets = [Concrete::default(), Concrete::default()];
        let mut recovery = WarmCapacity::default();
        for (i, key) in keys.iter().enumerate() {
            plan.stock(key.clone());
            targets[(i + round) % 2].keys.insert(key.clone());
            let failure = keys[i % 2].clone();
            recovery.depend(failure.clone(), &HashSet::from([key.clone()]));
            recovery.reject(failure);
        }
        let mut manifest = VecDeque::new();
        plan.enqueue_into(&mut WarmCapacity::default(), &mut manifest);
        if round == 0 {
            expected = manifest.clone();
        }
        assert_eq!(expected.len(), keys.len());
        assert!(manifest == expected);
        let mut concrete = PsoPrewarmQueue::<(MaterialPipelineKey, PassPipeline)>::default();
        Concrete::enqueue_for(
            &mut targets,
            None,
            &mut WarmCapacity::default(),
            &mut concrete,
        );
        assert!(concrete.pending().eq(&expected));
        let mut recovered = VecDeque::new();
        recovery.recover(&mut recovered);
        assert!(recovered == expected);
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn individual_and_group_admission_classify_invalid_and_unsupported_targets_alike() {
    let gpu = crate::gpu::gpu_driven::noop_gpu(None);
    let mut pipelines = Pipelines::new(&gpu, None);
    let key = MaterialPipelineKey::stock(MaterialLayoutTier::FullPbr, false, true);
    for (format, expected) in [
        (wgpu::TextureFormat::Depth32Float, Outcome::Failed),
        (wgpu::TextureFormat::Bc1RgbaUnorm, Outcome::Unsupported),
    ] {
        let pass = PassPipeline::Sky(
            format,
            MsaaSamples::Off,
            false,
            super::super::OpaqueMrt::COLOR,
        );
        assert_eq!(
            pipelines.prewarm_one(key.clone(), None, pass, 1, true),
            expected
        );
        let group = WarmGroup {
            shader: None,
            passes: HashSet::from([pass]),
        };
        let mut report = PsoPrewarmReport::default();
        pipelines.prewarm_group(
            key.clone(),
            group,
            1,
            &mut report,
            &mut WarmCapacity::default(),
        );
        let mut reference = PsoPrewarmReport::default();
        reference.record(expected, 1);
        assert_eq!(report, reference);
    }
}
