use super::*;

fn bindings(key: PbrViewLayoutKey) -> Vec<u32> {
    key.entries()
        .into_iter()
        .map(|entry| entry.binding)
        .collect()
}

#[test]
fn group_zero_uses_one_cloud_slot_and_keeps_transmission_independent() {
    for pass in [PbrViewPass::Lit, PbrViewPass::Transmission] {
        let clear = bindings(PbrViewLayoutKey::new(pass, false, false));
        let mut cloudy = bindings(PbrViewLayoutKey::new(pass, true, false));
        assert_eq!(clear.contains(&14), pass == PbrViewPass::Lit);
        assert!(clear.contains(&12));
        assert!(!clear.contains(&CLOUD_SHADOW_BINDING));
        assert!(cloudy.contains(&CLOUD_SHADOW_BINDING));
        cloudy.retain(|&binding| binding != CLOUD_SHADOW_BINDING);
        assert_eq!(clear, cloudy);
    }
}

#[test]
fn sparse_wind_is_vertex_only_and_keeps_shadow_offsets() {
    for pass in [
        PbrViewPass::Lit,
        PbrViewPass::Transmission,
        PbrViewPass::Unlit,
        PbrViewPass::Depth,
        PbrViewPass::Motion,
        PbrViewPass::Shadow,
    ] {
        let still = PbrViewLayoutKey::new(pass, false, false).entries();
        let wind = PbrViewLayoutKey::new(pass, false, true).entries();
        assert_eq!(wind[..still.len()], still);
        let [noise, sampler] = &wind[still.len()..] else {
            panic!("expected two wind bindings")
        };
        assert_eq!(noise.binding, WIND_NOISE_BINDING);
        assert_eq!(sampler.binding, WIND_SAMPLER_BINDING);
        assert_eq!(noise.visibility, wgpu::ShaderStages::VERTEX);
        assert_eq!(sampler.visibility, wgpu::ShaderStages::VERTEX);
        if pass == PbrViewPass::Shadow {
            let shadow = wind.iter().find(|entry| entry.binding == 6).unwrap();
            assert!(matches!(
                shadow.ty,
                wgpu::BindingType::Buffer {
                    has_dynamic_offset: true,
                    ..
                }
            ));
        }
    }
}

#[test]
fn webgpu_core_stock_and_custom_pipeline_layouts() {
    use crate::assert_webgpu_core_layout as check;
    use crate::gpu::pipeline::{
        TRANSMISSION_ENTRIES, atmosphere_entries, custom_entry, geometry_entries, sky_entries,
        stock_material_entries,
    };
    use nara_pbr_shader::Material3dBindingKind as Kind;

    #[cfg(feature = "shader-reflect")]
    nara_pbr_shader::binding_budget::assert_webgpu_core(
        "feature_surfaces",
        crate::shader::builtin::FEATURE_SURFACES(),
        false,
    );
    check("PBR sky", &[&sky_entries()]);
    check("Atmospheric sky", &[&atmosphere_entries()]);
    let geometry = geometry_entries();
    for (tier, color, textures, samplers) in [
        (MaterialLayoutTier::FullPbr, PbrViewPass::Lit, 2, 7),
        (MaterialLayoutTier::LeanPbr, PbrViewPass::Lit, 5, 9),
        (MaterialLayoutTier::LeanPbr, PbrViewPass::Lit, 6, 9),
        (MaterialLayoutTier::UnlitCustom, PbrViewPass::Unlit, 15, 15),
    ] {
        let stock = stock_material_entries(tier);
        for pass in [
            color,
            if color == PbrViewPass::Lit {
                PbrViewPass::LitMotion
            } else {
                PbrViewPass::UnlitMotion
            },
            PbrViewPass::Depth,
            PbrViewPass::Motion,
            PbrViewPass::Shadow,
        ] {
            let cloud = (tier == MaterialLayoutTier::FullPbr
                || tier == MaterialLayoutTier::LeanPbr && textures == 5)
                && matches!(pass, PbrViewPass::Lit | PbrViewPass::LitMotion);
            let label = format!("{tier:?}/{pass:?}");
            check(
                &label,
                &[
                    &PbrViewLayoutKey::new(pass, cloud, false).entries(),
                    &geometry,
                    &stock,
                ],
            );
            for scene_color in [false, true] {
                let kinds = [
                    Kind::Uniform { min_size: 16 },
                    Kind::Storage { min_size: 16 },
                ]
                .into_iter()
                .chain(scene_color.then_some(Kind::SceneColorImage))
                .chain(scene_color.then_some(Kind::SceneColorSampler))
                .chain(std::iter::repeat_n(
                    Kind::Texture2d,
                    textures - usize::from(scene_color),
                ))
                .chain(std::iter::repeat_n(
                    Kind::Sampler,
                    samplers - usize::from(scene_color),
                ));
                let mut custom = kinds
                    .enumerate()
                    .map(|(i, ty)| custom_entry(i as u32, ty))
                    .collect::<Vec<_>>();
                let key = PbrViewLayoutKey::new(pass, cloud, true);
                if key.mrt_velocity() {
                    custom.push(wgpu::BindGroupLayoutEntry {
                        visibility: wgpu::ShaderStages::VERTEX,
                        ..custom_entry(custom.len() as u32, Kind::Uniform { min_size: 16 })
                    });
                }
                let view = key.entries();
                check(
                    &format!("Custom {label}, scene color={scene_color}"),
                    &[&view, &geometry, &stock, &custom],
                );
            }
        }
    }
    for pass in [PbrViewPass::Transmission, PbrViewPass::TransmissionMotion] {
        let view = PbrViewLayoutKey::new(pass, true, false).entries();
        check(
            "Stock transmission",
            &[
                &view,
                &geometry,
                &stock_material_entries(MaterialLayoutTier::FullPbr),
                &TRANSMISSION_ENTRIES,
            ],
        );
    }
}
