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
    let mtoon = stock_material_entries(MaterialLayoutTier::MToon);
    assert_eq!(mtoon.len(), 19);
    for entry in &mtoon[..16] {
        assert_eq!(entry.visibility, wgpu::ShaderStages::FRAGMENT);
    }
    assert_eq!(
        mtoon[16].binding,
        nara_pbr_shader::MTOON_BINDING_OUTLINE_WIDTH_IMAGE
    );
    assert_eq!(mtoon[16].visibility, wgpu::ShaderStages::VERTEX);
    assert_eq!(
        mtoon[17].binding,
        nara_pbr_shader::MTOON_BINDING_OUTLINE_WIDTH_SAMPLER
    );
    assert_eq!(mtoon[17].visibility, wgpu::ShaderStages::VERTEX);
    assert_eq!(
        mtoon[18].binding,
        nara_pbr_shader::MTOON_BINDING_PARAMS_UNIFORM
    );
    assert_eq!(mtoon[18].visibility, wgpu::ShaderStages::VERTEX_FRAGMENT);
    for pass in [
        PbrViewPass::Lit,
        PbrViewPass::LitMotion,
        PbrViewPass::Depth,
        PbrViewPass::Motion,
        PbrViewPass::Shadow,
    ] {
        let cloud = matches!(pass, PbrViewPass::Lit | PbrViewPass::LitMotion);
        check(
            &format!("MToon/{pass:?}"),
            &[
                &PbrViewLayoutKey::new(pass, cloud, false).entries(),
                &geometry,
                &mtoon,
            ],
        );
    }
}

#[test]
fn raster_preflight_matches_stock_stage_visibility_without_requiring_compute() {
    use crate::gpu::pipeline::geometry_entries;
    use nara_render_core::gpu::{PipelineRequirementViolation as Error, device_capability_limits};
    use wgpu::{BindingType, BufferBindingType, DownlevelFlags, ShaderStages};
    let geometry = geometry_entries();
    let lit_motion = PbrViewLayoutKey::new(PbrViewPass::LitMotion, false, false).entries();
    for stage in [ShaderStages::VERTEX, ShaderStages::FRAGMENT] {
        let mut buffers = 0;
        let mut textures = 0;
        for entry in geometry
            .iter()
            .chain(&lit_motion)
            .filter(|entry| entry.visibility.contains(stage))
        {
            match entry.ty {
                BindingType::Buffer {
                    ty: BufferBindingType::Storage { .. },
                    ..
                } => buffers += 1,
                BindingType::StorageTexture { .. } => textures += 1,
                _ => {}
            }
        }
        assert_eq!(buffers, 7);
        if stage == ShaderStages::FRAGMENT {
            assert_eq!(textures, 2);
        }
    }
    let flags = DownlevelFlags::VERTEX_STORAGE | DownlevelFlags::FRAGMENT_STORAGE;
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 7,
        max_storage_textures_per_shader_stage: 2,
        ..Default::default()
    };
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    let req = PipelineRequirements::from_bind_group_layouts(&[&geometry, &lit_motion]);
    let check = |flags| {
        req.check(&device_capability_limits(
            &limits,
            flags,
            wgpu::Features::empty(),
        ))
    };
    assert_eq!(check(flags), Ok(()));
    assert_eq!(
        check(DownlevelFlags::VERTEX_STORAGE),
        Err(Error::FragmentStorage)
    );
    assert_eq!(
        check(DownlevelFlags::FRAGMENT_STORAGE),
        Err(Error::VertexStorage)
    );
    for (buffers, textures) in [(0, 2), (4, 2), (5, 2), (6, 2), (7, 1)] {
        let limited = wgpu::Limits {
            max_storage_buffers_per_shader_stage: buffers,
            max_storage_textures_per_shader_stage: textures,
            ..Default::default()
        };
        assert!(matches!(
            req.check(&device_capability_limits(
                &limited,
                flags,
                wgpu::Features::empty()
            )),
            Err(Error::Stage(..))
        ));
    }
}

#[test]
fn every_view_layout_has_a_unique_inline_bind_group_slot() {
    use PbrViewPass::*;
    let mut slots = [false; PbrViewLayoutKey::COUNT];
    for pass in [
        Lit,
        Unlit,
        Transmission,
        Depth,
        TransmissionMotion,
        LitMotion,
        UnlitMotion,
        Motion,
        Shadow,
    ] {
        for cloud in [false, true] {
            for wind in [false, true] {
                let key = PbrViewLayoutKey::new(pass, cloud, wind);
                assert!(
                    !std::mem::replace(&mut slots[key.index()], true),
                    "duplicate slot for {key:?}"
                );
            }
        }
    }
    assert!(slots.into_iter().all(|used| used));
}
