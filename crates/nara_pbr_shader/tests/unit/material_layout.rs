use naga::{AddressSpace, Binding, BuiltIn, ImageClass, TypeInner};

use super::*;
use crate::builtin::{
    PBR, PBR_FALLBACK_FULL_NO_CLOUD, PBR_FALLBACK_UNLIT, PBR_NO_CLOUD, PBR_TRANSMISSION,
    PBR_TRANSMISSION_NO_CLOUD,
};

#[test]
fn stock_variants_keep_default_limits_shared_coverage_and_invariant_projection() {
    use MaterialLayoutTier::*;
    for (source, tier, cloud, transmission) in [
        (PBR(), FullPbr, true, false),
        (PBR_NO_CLOUD(), FullPbr, false, false),
        (PBR_TRANSMISSION(), FullPbr, true, true),
        (PBR_TRANSMISSION_NO_CLOUD(), FullPbr, false, true),
        (PBR_FALLBACK_FULL(), FullPbr, true, false),
        (PBR_FALLBACK_FULL_NO_CLOUD(), FullPbr, false, false),
        (crate::builtin::PBR_LEAN(), LeanPbr, true, false),
        (crate::builtin::PBR_LEAN_NO_CLOUD(), LeanPbr, false, false),
        (PBR_FALLBACK_UNLIT(), UnlitCustom, false, false),
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = validate_wgsl(&module, source).unwrap();
        assert_group_zero(&module, &info, tier, cloud, transmission, false, false);
        let mut material_slots: Vec<_> = module
            .global_variables
            .iter()
            .filter_map(|(_, global)| {
                let binding = global.binding.as_ref()?;
                (binding.group == 2).then_some(binding.binding)
            })
            .collect();
        material_slots.sort_unstable();
        assert_eq!(
            material_slots,
            (0..2 * tier.material_texture_slots() as u32)
                .filter(|binding| tier != MaterialLayoutTier::FullPbr
                    || !matches!(binding, 11 | 12 | 13 | 18 | 19))
                .collect::<Vec<_>>()
        );
        for (index, entry) in module.entry_points.iter().enumerate() {
            let name = entry.name.as_str();
            let entry_info = info.get_entry_point(index);
            if matches!(
                name,
                "vs_mesh"
                    | "vs_mesh_aux"
                    | "vs_mesh_indirect"
                    | "vs_mesh_indirect_aux"
                    | "vs_shadow"
                    | "vs_shadow_aux"
                    | "vs_shadow_indirect"
                    | "vs_shadow_indirect_aux"
            ) {
                let output = entry.function.result.as_ref().unwrap();
                let TypeInner::Struct { members, .. } = &module.types[output.ty].inner else {
                    panic!()
                };
                assert_eq!(members.len(), 11);
                assert_eq!(
                    members[0].binding,
                    Some(Binding::BuiltIn(BuiltIn::Position { invariant: true }))
                );
            }
            if matches!(
                name,
                "fs_shadow_mask"
                    | "fs_depth_mask"
                    | "fs_depth_mask_lod"
                    | "fs_outline_mask"
                    | "fs_outline_mask_lod"
                    | "fs_outline_blend"
                    | "fs_outline_blend_lod"
                    | "fs_xray_mask"
                    | "fs_xray_mask_lod"
                    | "fs_bloom_mask_mask"
                    | "fs_bloom_mask_mask_lod"
                    | "fs_bloom_mask_blend"
                    | "fs_bloom_mask_blend_lod"
            ) {
                let coverage = if name == "fs_shadow_mask" {
                    "material_surface"
                } else {
                    "coverage_surface"
                };
                assert!(entry.function.body.iter().any(|stmt| matches!(stmt,
                    Statement::Call { function, .. } if module.functions[*function].name.as_deref() == Some(coverage)
                )), "{name}");
            }
            if name == "fs_opaque" {
                let mut resources = [0; 4];
                for (handle, global) in module.global_variables.iter() {
                    if entry_info[handle].is_empty() {
                        continue;
                    }
                    match (&global.space, &module.types[global.ty].inner) {
                        (AddressSpace::Uniform, _) => resources[0] += 1,
                        (AddressSpace::Storage { .. }, _) => resources[1] += 1,
                        (
                            AddressSpace::Handle,
                            TypeInner::Image {
                                class: ImageClass::Sampled { .. } | ImageClass::Depth { .. },
                                ..
                            },
                        ) => resources[2] += 1,
                        (AddressSpace::Handle, TypeInner::Sampler { .. }) => resources[3] += 1,
                        _ => {}
                    }
                }
                let slots = tier.material_texture_slots();
                assert_eq!(
                    resources,
                    match tier {
                        MaterialLayoutTier::UnlitCustom => [1, 2, slots, slots],
                        MaterialLayoutTier::LeanPbr =>
                            [2, 7, slots + 5 + usize::from(cloud), slots + 2],
                        MaterialLayoutTier::FullPbr => {
                            [2 + usize::from(transmission), 7, 13 + usize::from(cloud), 9]
                        }
                        MaterialLayoutTier::MToon => {
                            unreachable!(
                                "MToon binding counts are verified in webgpu_core_mtoon_binding_budget"
                            )
                        }
                    },
                    "{tier:?} cloud={cloud} transmission={transmission}"
                );
            }
        }
    }
}

#[test]
fn sparse_material_variants_match_exact_group_zero_usage() {
    use MaterialLayoutTier::*;
    for tier in [FullPbr, LeanPbr, UnlitCustom] {
        for wind in [false, true] {
            let vertex = if wind {
                VERTEX.replace("vec3f(0.0, 0.5, 0.0)", "vec3f(textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).x)")
            } else {
                VERTEX.to_owned()
            };
            let compiled = compile_material_3d(
                &format!("{vertex}{SURFACE}"),
                None,
                Material3dOptions {
                    tier,
                    ..Default::default()
                },
            )
            .unwrap();
            for cloud in [false, true] {
                let source = compiled.gpu_source(cloud);
                let module = parse_wgsl(&source).unwrap();
                let info = validate_wgsl(&module, &source).unwrap();
                assert_group_zero(
                    &module,
                    &info,
                    tier,
                    tier != UnlitCustom && cloud,
                    false,
                    wind,
                    true,
                );
            }
        }
    }
}

fn assert_group_zero(
    module: &naga::Module,
    info: &naga::valid::ModuleInfo,
    tier: MaterialLayoutTier,
    cloud: bool,
    transmission: bool,
    wind: bool,
    surface_hook: bool,
) {
    let mut color = vec![0];
    if tier != MaterialLayoutTier::UnlitCustom {
        color.extend([1, 4, 5, 7, 8, 9, 10, 11, 12, 13]);
        color.extend((!transmission).then_some(14));
        color.extend([15, 16]);
        color.extend(cloud.then_some(CLOUD_SHADOW_BINDING));
        if transmission {
            color.extend([21, 22]);
        }
        color.push(25);
    }
    for (index, entry) in module.entry_points.iter().enumerate() {
        let mut expected = match entry.name.as_str() {
            "vs_mesh" | "vs_mesh_indirect" | "vs_mesh_aux" | "vs_mesh_indirect_aux" => vec![0],
            "vs_shadow" | "vs_shadow_aux" | "vs_shadow_indirect" | "vs_shadow_indirect_aux" => {
                vec![0, 6]
            }
            "vs_sky" | "fs_shadow_lod" | "fs_wireframe" | "fs_bloom_mask" => vec![],
            "fs_sky" => vec![0, 2, 3, 10, 12, 16],
            "fs_depth_lod"
            | "fs_wireframe_lod"
            | "fs_depth_mask"
            | "fs_depth_mask_lod"
            | "fs_outline"
            | "fs_outline_lod"
            | "fs_outline_mask"
            | "fs_outline_mask_lod"
            | "fs_outline_blend"
            | "fs_outline_blend_lod"
            | "fs_xray"
            | "fs_xray_lod"
            | "fs_xray_mask"
            | "fs_xray_mask_lod"
            | "fs_bloom_mask_lod"
            | "fs_bloom_mask_mask"
            | "fs_bloom_mask_mask_lod"
            | "fs_bloom_mask_blend"
            | "fs_bloom_mask_blend_lod" => vec![0],
            "fs_shadow_mask" => surface_hook
                .then_some(0)
                .into_iter()
                .chain((tier == MaterialLayoutTier::FullPbr).then_some(6))
                .collect(),
            "fs_opaque" | "fs_opaque_lod" | "fs_mask" | "fs_mask_lod" | "fs_blend"
            | "fs_blend_lod" => color.clone(),
            name => panic!("missing Group 0 contract for {name}"),
        };
        if wind
            && matches!(
                entry.name.as_str(),
                "vs_mesh"
                    | "vs_mesh_aux"
                    | "vs_mesh_indirect"
                    | "vs_mesh_indirect_aux"
                    | "vs_shadow"
                    | "vs_shadow_aux"
                    | "vs_shadow_indirect"
                    | "vs_shadow_indirect_aux"
            )
        {
            expected.extend([WIND_NOISE_BINDING, WIND_SAMPLER_BINDING]);
        }
        let entry_info = info.get_entry_point(index);
        let mut actual: Vec<_> = module
            .global_variables
            .iter()
            .filter_map(|(handle, global)| {
                let binding = global.binding.as_ref()?;
                (binding.group == 0 && !entry_info[handle].is_empty()).then_some(binding.binding)
            })
            .collect();
        actual.sort_unstable();
        assert_eq!(
            actual, expected,
            "{tier:?} {} cloud={cloud} wind={wind} transmission={transmission}",
            entry.name
        );
    }
}
