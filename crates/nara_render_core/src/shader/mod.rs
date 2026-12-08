//! Build-time stock shaders and optional WESL authoring.

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
mod import;
#[cfg(feature = "shader-wesl")]
mod lowering;
#[cfg(feature = "material")]
mod post_process;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub mod uniformity;
#[cfg(feature = "shader-wesl")]
mod wesl;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub mod wgsl;

#[cfg(any(feature = "material", feature = "shader-wesl"))]
const MAX_SHADER_SOURCE_BYTES: usize = 1024 * 1024;

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::{
    lower_project_wesl, register_material_3d_wesl_importer, register_post_process_wesl_importer,
};
#[cfg(all(feature = "material", feature = "runtime"))]
pub use self::post_process::PostProcessShaderLoader;
#[cfg(feature = "material")]
pub use self::post_process::{
    PostProcessShaderAsset, PostProcessShaderError, validate_post_process_wgsl,
};
#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_wesl, lower_wesl, lower_wesl_modules,
    validate_shader_wgsl, wesl_library_fingerprint,
};
#[cfg(all(feature = "material", feature = "shader-wesl"))]
pub use self::wesl::{compile_post_process_wesl, compile_post_process_wesl_modules};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

#[cfg(test)]
mod tests {
    use super::builtin;

    fn assert_wgsl_float_literals_fit_f32(name: &str, wgsl: &str) {
        let max_f32 = f64::from(f32::MAX);
        let bytes = wgsl.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            let prev_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_ident && bytes[i].is_ascii_digit() {
                if bytes[i] == b'0' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') {
                    i += 2;
                    while i < bytes.len()
                        && (bytes[i].is_ascii_hexdigit()
                            || matches!(
                                bytes[i],
                                b'.' | b'p' | b'P' | b'+' | b'-' | b'f' | b'h' | b'u' | b'i'
                            ))
                    {
                        i += 1;
                    }
                    continue;
                }
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let mut is_float = false;
                if i < bytes.len() && bytes[i] == b'.' {
                    is_float = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    is_float = true;
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let end = i;
                if i < bytes.len() && matches!(bytes[i], b'f' | b'h' | b'u' | b'i') {
                    i += 1;
                }
                if is_float {
                    let literal = &wgsl[start..end];
                    let value: f64 = literal.parse().unwrap_or_else(|error| {
                        panic!("{name}: failed to parse WGSL float literal {literal:?}: {error}")
                    });
                    assert!(
                        value.is_finite() && value.abs() <= max_f32,
                        "{name}: WGSL float literal {literal:?} exceeds strict f32::MAX ({max_f32:e})"
                    );
                }
                continue;
            }
            i += 1;
        }
    }

    #[test]
    fn builtin_shaders_keep_float_literals_within_strict_wgsl_f32_range() {
        for (name, wgsl) in [
            ("CANVAS", builtin::CANVAS),
            ("POST_PROCESS", builtin::POST_PROCESS),
            ("POST_EFFECTS", builtin::POST_EFFECTS),
            ("DEBUG_LINES", builtin::DEBUG_LINES),
            ("EDITOR_GIZMO", builtin::EDITOR_GIZMO),
            ("EDITOR_GIZMO_3D", builtin::EDITOR_GIZMO_3D),
            ("LIGHTING_2D", builtin::LIGHTING_2D),
            ("TRAIL_VERTEX_2D", builtin::TRAIL_VERTEX_2D),
            ("SPRITE_QUAD", builtin::SPRITE_QUAD),
            ("SPRITE_QUAD_MATERIAL", builtin::SPRITE_QUAD_MATERIAL),
            ("TILE_VERTEX_UNIFORM", builtin::TILE_VERTEX_UNIFORM),
            ("TILE_VERTEX_IMMEDIATE", builtin::TILE_VERTEX_IMMEDIATE),
            ("PBR", builtin::PBR),
            ("PBR_MATERIAL_FULL", builtin::PBR_MATERIAL_FULL),
            ("PBR_MATERIAL_LEAN", builtin::PBR_MATERIAL_LEAN),
            ("PBR_MATERIAL_UNLIT", builtin::PBR_MATERIAL_UNLIT),
            ("PBR_FALLBACK_FULL", builtin::PBR_FALLBACK_FULL),
            ("PBR_FALLBACK_LEAN", builtin::PBR_FALLBACK_LEAN),
            ("PBR_FALLBACK_UNLIT", builtin::PBR_FALLBACK_UNLIT),
            ("ATMOSPHERIC_SKY", builtin::ATMOSPHERIC_SKY),
            ("IBL_ATMOSPHERIC_PROJECT", builtin::IBL_ATMOSPHERIC_PROJECT),
            ("IBL_BAKE", builtin::IBL_BAKE),
            ("MSAA_DEPTH", builtin::MSAA_DEPTH),
            ("GTAO", builtin::GTAO),
            ("PBR_VFX", builtin::PBR_VFX),
            ("PBR_VFX_MSAA", builtin::PBR_VFX_MSAA),
            ("DECALS", builtin::DECALS),
            ("DECALS_MSAA", builtin::DECALS_MSAA),
        ] {
            assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
        assert!(
            !builtin::IBL_BAKE.contains("fn unit("),
            "standalone IBL_BAKE shader should strip unused core::math::unit"
        );
    }

    #[cfg(any(feature = "material", feature = "shader-wesl"))]
    #[test]
    fn strip_preserves_all_lighting_trail_and_gizmo_entry_points() {
        use naga::ShaderStage::{Compute, Fragment, Vertex};
        use naga::valid::{Capabilities, ValidationFlags, Validator};

        for (name, source, entries) in [
            (
                "LIGHTING_2D",
                builtin::LIGHTING_2D,
                &[
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                    (Fragment, "fs_mixed"),
                    (Fragment, "fs_alpha"),
                ][..],
            ),
            (
                "TILED_LIGHTS_2D",
                builtin::TILED_LIGHTS_2D,
                &[(Compute, "bin_lights")][..],
            ),
            (
                "SHADOW_FIELD_2D",
                builtin::SHADOW_FIELD_2D,
                &[(Compute, "seed"), (Compute, "flood"), (Compute, "evaluate")][..],
            ),
            (
                "TRAIL_VERTEX_2D",
                builtin::TRAIL_VERTEX_2D,
                &[(Vertex, "vs_main")][..],
            ),
            (
                "EDITOR_GIZMO_3D",
                builtin::EDITOR_GIZMO_3D,
                &[
                    (Vertex, "vs_geometry"),
                    (Vertex, "vs_grid"),
                    (Fragment, "fs_visible"),
                    (Fragment, "fs_occluded"),
                    (Fragment, "fs_grid"),
                ][..],
            ),
        ] {
            let module = naga::front::wgsl::parse_str(source).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::empty())
                .validate(&module)
                .unwrap();
            assert_eq!(module.entry_points.len(), entries.len(), "{name}");
            for &(stage, entry) in entries {
                assert!(
                    module
                        .entry_points
                        .iter()
                        .any(|point| point.stage == stage && point.name == entry),
                    "{name} is missing {stage:?} entry point {entry}"
                );
            }
        }
    }
}
