//! Compiled stock shaders owned by editor world-space overlays.

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use naga::{
        ShaderStage::{Fragment, Vertex},
        valid::{Capabilities, ValidationFlags, Validator},
    };

    use super::builtin;

    #[test]
    fn builtin_float_literals_fit_f32() {
        for &(name, wgsl) in builtin::ALL_BUILTINS {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }

    #[test]
    fn strip_preserves_gizmo_entry_points() {
        for (name, source, expected) in [
            (
                "EDITOR_GIZMO",
                builtin::EDITOR_GIZMO,
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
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
            Validator::new(ValidationFlags::all(), Capabilities::LINEAR_INTERPOLATION)
                .validate(&module)
                .unwrap();
            let actual: HashSet<_> = module
                .entry_points
                .iter()
                .map(|point| (point.stage, point.name.as_str()))
                .collect();
            let expected: HashSet<_> = expected.iter().copied().collect();
            assert_eq!(actual, expected, "{name}");
        }
    }
}
