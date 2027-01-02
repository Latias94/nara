use super::builtin;
include!("../common/msl.rs");
use nara_pbr_shader::{builtin as pbr, replay};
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
