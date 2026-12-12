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
