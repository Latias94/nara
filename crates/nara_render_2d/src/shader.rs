//! Compiled stock shaders owned by this renderer.

#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
mod tests {
    #[test]
    fn builtin_float_literals_fit_f32() {
        for &(name, wgsl) in super::builtin::ALL_BUILTINS {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }

    #[test]
    fn builtin_entry_points_survive_lowering() {
        use naga::{
            ShaderStage::{Compute, Fragment, Vertex},
            valid::{Capabilities, ValidationFlags, Validator},
        };

        use super::builtin::*;

        let sprite_material = format!(
            "{SPRITE_QUAD_MATERIAL}\nfn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {{ return sampled * tint; }}"
        );
        let normal_material = format!(
            "{SPRITE_QUAD_NORMAL_MATERIAL}\nfn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {{ return sampled * tint; }}"
        );
        let sprite_entries = &[
            (Vertex, "vs_main"),
            (Fragment, "fs_opaque"),
            (Fragment, "fs_main"),
        ];
        let normal_entries = &[
            (Vertex, "vs_main"),
            (Fragment, "fs_opaque"),
            (Fragment, "fs_main"),
            (Fragment, "fs_coverage_opaque"),
            (Fragment, "fs_coverage_main"),
        ];
        let cases: &[(&str, &str, Capabilities, &[_])] = &[
            (
                "LIGHTING_2D",
                LIGHTING_2D,
                Capabilities::empty(),
                &[
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                    (Fragment, "fs_mixed"),
                    (Fragment, "fs_alpha"),
                ],
            ),
            (
                "TILED_LIGHTS_2D",
                TILED_LIGHTS_2D,
                Capabilities::empty(),
                &[(Compute, "bin_lights")],
            ),
            (
                "SHADOW_FIELD_2D",
                SHADOW_FIELD_2D,
                Capabilities::empty(),
                &[(Compute, "seed"), (Compute, "flood"), (Compute, "evaluate")],
            ),
            (
                "TRAIL_VERTEX_2D",
                TRAIL_VERTEX_2D,
                Capabilities::empty(),
                &[(Vertex, "vs_main")],
            ),
            (
                "SPRITE_QUAD",
                SPRITE_QUAD,
                Capabilities::empty(),
                sprite_entries,
            ),
            (
                "SPRITE_QUAD_MATERIAL",
                &sprite_material,
                Capabilities::empty(),
                sprite_entries,
            ),
            (
                "SPRITE_QUAD_NORMAL",
                SPRITE_QUAD_NORMAL,
                Capabilities::empty(),
                normal_entries,
            ),
            (
                "SPRITE_QUAD_NORMAL_MATERIAL",
                &normal_material,
                Capabilities::empty(),
                normal_entries,
            ),
            (
                "TILE_VERTEX_UNIFORM",
                TILE_VERTEX_UNIFORM,
                Capabilities::empty(),
                &[(Vertex, "vs_tile")],
            ),
            (
                "TILE_VERTEX_IMMEDIATE",
                TILE_VERTEX_IMMEDIATE,
                Capabilities::IMMEDIATES,
                &[(Vertex, "vs_tile")],
            ),
        ];
        for &(name, source, capabilities, entries) in cases {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
            Validator::new(ValidationFlags::all(), capabilities)
                .validate(&module)
                .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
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
