use super::builtin;
use naga::{
    ImageClass, TypeInner,
    back::{msl, pipeline_constants},
};
use nara_pbr_shader::{builtin as pbr, replay};
use nara_shader_build::wgsl::{parse_wgsl, validate_wgsl};

#[test]
fn builtin_float_literals_fit_f32() {
    for (name, wgsl) in builtin::all_builtins() {
        nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
    }
}

#[test]
fn stock_ibl_bake_strips_unused_helpers() {
    assert!(!builtin::IBL_BAKE().contains("fn unit("));
}

fn assert_msl(name: &str, source: &str) {
    let module = parse_wgsl(source).unwrap_or_else(|e| panic!("{name}: {e}"));
    // Inspect the original IR before specialization can remove an unused helper.
    // Naga 30's Metal writer expects storage images to come from global bindings.
    let helpers = module
        .functions
        .iter()
        .map(|(_, f)| (f.name.as_deref().unwrap_or("<unnamed>"), f));
    let entries = module
        .entry_points
        .iter()
        .map(|ep| (ep.name.as_str(), &ep.function));
    for (function, body) in helpers.chain(entries) {
        for (index, argument) in body.arguments.iter().enumerate() {
            assert!(
                !matches!(
                    module.types[argument.ty].inner,
                    TypeInner::Image {
                        class: ImageClass::Storage { .. },
                        ..
                    }
                ),
                "{name}: {function} argument {index} is a storage texture"
            );
        }
    }
    let info = validate_wgsl(&module, source).unwrap_or_else(|e| panic!("{name}: {e}"));
    let (module, info) =
        pipeline_constants::process_overrides(&module, &info, None, &Default::default())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut options = msl::Options {
        fake_missing_bindings: false,
        lang_version: (3, 0),
        ..Default::default()
    };
    // Assign dense test slots for the resources reachable from each stage. The
    // writer otherwise emits placeholders for missing bindings by default.
    for (index, entry) in module.entry_points.iter().enumerate() {
        let usage = info.get_entry_point(index);
        let mut bindings = msl::EntryPointResources::default();
        let (mut buffers, mut textures, mut samplers) = (0.., 0.., 0..);
        for (handle, global) in module.global_variables.iter() {
            let Some(binding) = global.binding else {
                continue;
            };
            if usage[handle].is_empty() {
                continue;
            }
            let mut target = msl::BindTarget::default();
            match module.types[global.ty].inner {
                TypeInner::Image { .. } => target.texture = textures.next(),
                TypeInner::Sampler { .. } => {
                    target.sampler = samplers.next().map(msl::BindSamplerTarget::Resource)
                }
                _ => target.buffer = buffers.next(),
            }
            target.mutable = usage[handle].contains(naga::valid::GlobalUse::WRITE);
            assert!(
                bindings.resources.insert(binding, target).is_none(),
                "{name}/{}",
                entry.name
            );
        }
        bindings.sizes_buffer = buffers.next();
        options
            .per_entry_point_map
            .insert(entry.name.clone(), bindings);
    }
    let (_, translation) = msl::write_string(&module, &info, &options, &Default::default())
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(!module.entry_points.is_empty(), "{name}");
    assert_eq!(
        translation.entry_point_names.len(),
        module.entry_points.len(),
        "{name}"
    );
    for (entry, result) in module
        .entry_points
        .iter()
        .zip(translation.entry_point_names)
    {
        result.unwrap_or_else(|e| panic!("{name}/{}: {e}", entry.name));
    }
}

#[test]
fn builtin_shaders_lower_to_msl() {
    for (name, source) in builtin::all_builtins() {
        assert_msl(name, source);
    }
    // The dependency's generated all_builtins() is local to its own unit tests.
    macro_rules! stock {
        ($($shader:ident),+ $(,)?) => { $(assert_msl(stringify!($shader), pbr::$shader());)+ };
    }
    stock!(
        OIT_COMPOSITE,
        MTOON,
        MTOON_NO_CLOUD,
        MTOON_OUTLINE,
        MTOON_OUTLINE_NO_CLOUD,
        PBR,
        PBR_NO_CLOUD,
        PBR_LEAN,
        PBR_LEAN_NO_CLOUD,
        PBR_TRANSMISSION,
        PBR_TRANSMISSION_NO_CLOUD,
        PBR_FALLBACK_FULL,
        PBR_FALLBACK_FULL_NO_CLOUD,
        PBR_FALLBACK_UNLIT,
    );
}

#[test]
fn material_replays_lower_to_msl() {
    let surface = "nara_surface_";
    let motion = "nara_motion_";
    let full = pbr::PBR();
    let glass = pbr::PBR_TRANSMISSION();
    for (name, base, prefix, extension) in [
        (
            "transparent_material",
            full,
            surface,
            builtin::transparent_material(),
        ),
        ("normal_material", full, surface, builtin::normal_material()),
        ("mrt_normal", full, motion, builtin::mrt_normal()),
        ("mrt_velocity", full, motion, builtin::mrt_velocity()),
        ("mrt_both", full, motion, builtin::mrt_both()),
        (
            "mrt_glass_normal",
            glass,
            motion,
            builtin::mrt_glass_normal(),
        ),
        ("mrt_glass_both", glass, motion, builtin::mrt_glass_both()),
        (
            "reflectance_full",
            full,
            surface,
            builtin::reflectance_full(),
        ),
        (
            "reflectance_lean",
            pbr::PBR_LEAN(),
            surface,
            builtin::reflectance_lean(),
        ),
        (
            "reflectance_unlit",
            pbr::PBR_FALLBACK_UNLIT(),
            surface,
            builtin::reflectance_unlit(),
        ),
        ("motion_material", full, motion, builtin::motion_material()),
        (
            "motion_material_msaa",
            full,
            motion,
            builtin::motion_material_msaa(),
        ),
        ("oit_material", full, surface, pbr::oit_material()),
        ("mtoon_oit", pbr::MTOON(), surface, pbr::oit_material()),
    ] {
        let (_, source) = replay::append_source(base, prefix, extension);
        assert_msl(name, &source);
    }
}

#[test]
fn material_bases_and_view_variants_lower_to_msl() {
    use nara_pbr_shader::{Material3dOptions, MaterialLayoutTier::*, compile_material_3d};

    // PBR_MATERIAL_* and PBR_VIEW_* are incomplete until linked with material hooks.
    const LIGHTING: &str =
        "fn lighting_custom(i: LightingCustomInput) -> vec3f { return i.shaded_color; }";
    const DIRECT: &str = "fn direct_light_custom(i: DirectLightingInput) -> DirectLightingOutput {
        return DirectLightingOutput(i.stock_diffuse, i.stock_specular); }";
    const INDIRECT: &str =
        "fn indirect_light_custom(i: IndirectLightingInput) -> IndirectLightingOutput {
        return IndirectLightingOutput(i.stock_diffuse, i.stock_specular); }";
    const COVERAGE: &str =
        "fn shadow_coverage(i: ShadowCoverageInput) -> f32 { return i.base_color_alpha; }";
    const WIND: &str = "fn vertex_displace(i: VertexDisplaceInput) -> VertexDisplacement {
        let w = textureSampleLevel(world_wind_noise, world_wind_sampler, i.wind_uv, 0.0).r;
        return VertexDisplacement(vec3f(w, 0.0, 0.0), i.world_normal, i.world_tangent); }";
    for (tier, uses_scene_color) in [
        (FullPbr, false),
        (FullPbr, true),
        (LeanPbr, false),
        (UnlitCustom, false),
    ] {
        let options = Material3dOptions {
            tier,
            uses_scene_color,
            vertex_bounds_padding: 1.0,
        };
        let lighting = [("", ""), (DIRECT, ""), ("", INDIRECT), (DIRECT, INDIRECT)];
        let unlit = tier == UnlitCustom;
        for coverage in ["", COVERAGE] {
            let base = format!(
                "{tier:?} scene={uses_scene_color} coverage={}",
                !coverage.is_empty()
            );
            for (index, &(direct, indirect)) in
                lighting.iter().take(if unlit { 1 } else { 4 }).enumerate()
            {
                for wind in ["", WIND] {
                    let hooks = [LIGHTING, coverage, direct, indirect, wind].join("\n");
                    let material = compile_material_3d(&hooks, None, options).unwrap();
                    if index == 0 && wind.is_empty() {
                        assert_msl(&base, material.source());
                    }
                    assert_eq!(material.view_resources().wind_field, !wind.is_empty());
                    for cloud in [false, true].into_iter().take(if unlit { 1 } else { 2 }) {
                        let name = format!(
                            "{base} lighting={index} wind={} cloud={cloud}",
                            !wind.is_empty()
                        );
                        assert_msl(&name, &material.gpu_source(cloud));
                    }
                }
            }
        }
    }
}

#[test]
fn mrt_background_locations_lower_to_msl() {
    let source = builtin::ATMOSPHERIC_SKY();
    assert_msl("mrt background", source);
    let module = parse_wgsl(source).unwrap();
    for pass in ["sky", "box", "clear"] {
        for (suffix, count) in [("pair", 2), ("triple", 3)] {
            let name = format!("fs_{pass}_{suffix}");
            let entry = module.entry_points.iter().find(|e| e.name == name).unwrap();
            let ty = entry.function.result.as_ref().unwrap().ty;
            let TypeInner::Struct { members, .. } = &module.types[ty].inner else {
                panic!("{name}")
            };
            assert_eq!(members.len(), count);
            for (i, member) in members.iter().enumerate() {
                assert!(
                    matches!(member.binding, Some(naga::Binding::Location { location, .. }) if location as usize == i)
                );
            }
        }
    }
}
