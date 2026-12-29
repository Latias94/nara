use super::*;
use crate::gpu::reflectance::SurfaceReplay;
use MaterialLayoutTier::{FullPbr, LeanPbr, UnlitCustom};
use PbrSpecializationPolicy::*;
use std::collections::HashSet;

const COLOR: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const MESH: MeshPipeline = MeshPipeline {
    topology: wgpu::PrimitiveTopology::TriangleList,
    alpha: PsoAlphaMode::Opaque,
    dithered: false,
    double_sided: false,
    reflected: false,
    indirect: false,
    stream: crate::gpu::pipeline::VertexStream::Rest,
    has_aux: false,
};

fn mesh() -> PassPipeline {
    PassPipeline::new(
        DrawPass::Scene(COLOR, MsaaSamples::Off, OpaqueMrt::COLOR),
        MESH,
        false,
        DrawLayer::Opaque,
    )
}

fn full(policy: PbrSpecializationPolicy, bits: u8) -> PipelineKey {
    MaterialPipelineKey::stock(FullPbr, false, true)
        .physical(mesh().specialized(policy.resolve(PbrSpecialization(bits))))
}

#[test]
fn fine_preserves_all_full_specialization_bits() {
    assert_eq!(PbrSpecializationPolicy::default(), FineGrained);
    for bits in 0..=255 {
        let pass = full(FineGrained, bits).0;
        assert_eq!(pass.specialization().0, bits);
        let constants = pass.specialization().constants();
        let uploaded = pass.fragment_constants(FullPbr, &constants);
        assert_eq!(uploaded.len(), 8);
        for (id, &(key, value)) in uploaded.iter().enumerate() {
            assert_eq!(key, id.to_string());
            assert_eq!(value, f64::from((bits >> id) & 1));
        }
    }
}

#[test]
fn coarse_preserves_tier2_and_collapses_lighting() {
    assert_eq!(PbrSpecialization::LIGHTING_BITS.0, 0xfe);
    let mut keys = HashSet::new();
    for bits in 0..=255 {
        let key = full(CoarseLighting, bits);
        assert_eq!(key.0.specialization().0, bits | 0xfe);
        keys.insert(key);
    }
    assert_eq!(keys.len(), 2);
}

#[test]
fn selective_preserves_tier2_and_collapses_only_selected_bits() {
    for mask in 0..=255 {
        let policy = SelectiveLighting(PbrSpecialization(mask));
        for bits in 0..=255 {
            assert_eq!(
                full(policy, bits).0.specialization().0,
                bits | (mask & 0xfe)
            );
        }
    }
}

#[test]
fn lean_never_uploads_tier2_override() {
    for bits in 0..=255 {
        let pass = mesh()
            .specialized(PbrSpecialization(bits))
            .for_tier(LeanPbr);
        assert_eq!(pass.specialization().0, bits & 0xfe);
        let constants = pass.specialization().constants();
        let ids: Vec<_> = pass
            .fragment_constants(LeanPbr, &constants)
            .iter()
            .map(|c| c.0)
            .collect();
        assert_eq!(ids, ["1", "2", "3", "4", "5", "6", "7"]);
    }
}

#[test]
fn unlit_and_non_mesh_have_no_mesh_overrides() {
    let spec = PbrSpecialization(255);
    let constants = spec.constants();
    let unlit = mesh().specialized(spec).for_tier(UnlitCustom);
    assert_eq!(unlit.specialization().0, 0);
    assert!(unlit.fragment_constants(UnlitCustom, &constants).is_empty());
    let mtoon = mesh().specialized(spec).for_tier(MaterialLayoutTier::MToon);
    assert_eq!(mtoon.specialization().0, 0);
    assert!(
        mtoon
            .fragment_constants(MaterialLayoutTier::MToon, &constants)
            .is_empty()
    );
    let off = MsaaSamples::Off;
    for pass in [
        PassPipeline::Depth(MESH, off, false),
        PassPipeline::Motion(MESH, off, false),
        PassPipeline::SurfaceReplay(MESH, off, SurfaceReplay::Normals, false),
        PassPipeline::SurfaceReplay(MESH, off, SurfaceReplay::Reflectance, true),
        PassPipeline::Outline(MESH, off, true),
        PassPipeline::MToonOutline(MESH, COLOR, off, DrawLayer::Opaque, true),
        PassPipeline::MToonOutline(MESH, COLOR, off, DrawLayer::TransparentWithZWrite, true),
        PassPipeline::MToonOutline(MESH, COLOR, off, DrawLayer::Transparent, true),
        PassPipeline::MToonOutline(MESH, COLOR, off, DrawLayer::Oit, true),
        PassPipeline::Sky(COLOR, off, false, OpaqueMrt::COLOR),
        PassPipeline::Wireframe(MESH, COLOR, off),
        PassPipeline::Shadow(MESH),
    ] {
        for tier in [FullPbr, LeanPbr, UnlitCustom, MaterialLayoutTier::MToon] {
            assert!(pass.specialized(spec) == pass);
            assert!(pass.fragment_constants(tier, &constants).is_empty());
        }
    }
}

#[test]
fn coarse_keeps_structural_pipeline_dimensions() {
    let mut variants = vec![
        mesh(),
        mesh().with_cloud(true),
        PassPipeline::new(
            DrawPass::Scene(COLOR, MsaaSamples::Off, OpaqueMrt::COLOR),
            MeshPipeline {
                indirect: true,
                ..MESH
            },
            false,
            DrawLayer::Opaque,
        ),
        PassPipeline::new(DrawPass::Oit, MESH, false, DrawLayer::Oit),
    ];
    for (format, samples, mrt) in [
        (
            wgpu::TextureFormat::Rgba8Unorm,
            MsaaSamples::Off,
            OpaqueMrt::COLOR,
        ),
        (COLOR, MsaaSamples::X4, OpaqueMrt::COLOR),
        (
            COLOR,
            MsaaSamples::Off,
            OpaqueMrt {
                normal: true,
                velocity: false,
            },
        ),
        (
            COLOR,
            MsaaSamples::Off,
            OpaqueMrt {
                normal: false,
                velocity: true,
            },
        ),
    ] {
        variants.push(PassPipeline::new(
            DrawPass::Scene(format, samples, mrt),
            MESH,
            false,
            DrawLayer::Opaque,
        ));
    }
    for m in [
        MeshPipeline {
            has_aux: true,
            ..MESH
        },
        MeshPipeline {
            reflected: true,
            ..MESH
        },
        MeshPipeline {
            double_sided: true,
            ..MESH
        },
        MeshPipeline {
            dithered: true,
            ..MESH
        },
        MeshPipeline {
            topology: wgpu::PrimitiveTopology::LineList,
            ..MESH
        },
        MeshPipeline {
            alpha: PsoAlphaMode::Mask,
            ..MESH
        },
        MeshPipeline {
            alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Straight),
            ..MESH
        },
    ] {
        variants.push(PassPipeline::new(
            DrawPass::Scene(COLOR, MsaaSamples::Off, OpaqueMrt::COLOR),
            m,
            false,
            DrawLayer::new(m.alpha, false, false),
        ));
    }
    let mut keys = HashSet::new();
    for pass in variants {
        for tier in [FullPbr, LeanPbr] {
            let key = MaterialPipelineKey::stock(tier, false, true)
                .physical(pass.specialized(CoarseLighting.resolve(Default::default())));
            assert!(key.0.specialized(Default::default()) == pass);
            assert_eq!(
                key.0.view_key(tier, Default::default(), false),
                pass.view_key(tier, Default::default(), false)
            );
            assert!(keys.insert(key));
        }
    }
}

#[test]
fn web_default_policy_unifies_fog_without_forcing_heavy_lighting_or_tier2() {
    let policy = PbrSpecializationPolicy::WEB_DEFAULT;
    assert_eq!(policy, SelectiveLighting(PbrSpecialization::FOG));
    let main_view = PbrSpecialization::AREA_LIGHTS
        .with(PbrSpecialization::LOCAL_SHADOWS, true)
        .with(PbrSpecialization::COOKIES, true)
        .with(PbrSpecialization::DIRECTIONAL_SHADOW, true)
        .with(PbrSpecialization::PROBES, true)
        .with(PbrSpecialization::FOG, true);
    let rtt_view = main_view.with(PbrSpecialization::FOG, false);
    assert_eq!(policy.resolve(main_view), policy.resolve(rtt_view));
    assert!(!policy.resolve(rtt_view).contains(PbrSpecialization::GI));
    assert!(!policy.resolve(rtt_view).contains(PbrSpecialization::TIER2));
    assert!(
        policy
            .resolve(rtt_view.with(PbrSpecialization::TIER2, true))
            .contains(PbrSpecialization::TIER2)
    );
}

#[test]
fn background_psos_match_mesh_formats_and_preserve_surface_seeds() {
    for (normal, velocity) in [(true, false), (false, true), (true, true)] {
        let mrt = OpaqueMrt { normal, velocity };
        let targets = mrt.background_targets(COLOR);
        let active = targets.iter().flatten().collect::<Vec<_>>();
        assert_eq!(active.len(), mrt.count());
        assert_eq!(active[0].format, COLOR);
        assert_eq!(active[0].write_mask, wgpu::ColorWrites::ALL);
        assert!(
            active[1..]
                .iter()
                .all(|target| target.write_mask.is_empty())
        );
        if normal {
            assert_eq!(active[1].format, crate::gpu::gtao::NORMAL_FORMAT);
        }
        if velocity {
            assert_eq!(active.last().unwrap().format, crate::gpu::motion::FORMAT);
        }
        for atmosphere in [false, true] {
            let pass = PassPipeline::Sky(COLOR, MsaaSamples::Off, atmosphere, mrt);
            assert_eq!(pass.mrt(), mrt);
            assert!(!pass.uses_motion());
        }
    }
}
