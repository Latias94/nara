//! Compiled stock shaders owned by this renderer.

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use naga::{
        ShaderStage::{Compute, Fragment, Vertex},
        valid::{Capabilities, ValidationFlags, Validator},
    };

    use super::builtin;

    #[test]
    fn webgpu_core_world_binding_budget() {
        for (name, wgsl) in builtin::all_builtins() {
            for (entry, counts) in
                nara_pbr_shader::binding_budget::assert_webgpu_core(name, wgsl, false)
            {
                eprintln!("{entry} {counts:?}");
            }
        }
    }

    #[test]
    #[cfg(feature = "render")]
    fn webgpu_core_cloud_and_godray_layouts() {
        use crate::{clouds, godrays, gpu::check_volume_layouts};

        check_volume_layouts("Clouds", true, &clouds::raymarch_inputs());
        check_volume_layouts("Godrays", false, &godrays::raymarch_inputs());
    }

    #[test]
    fn builtin_float_literals_fit_f32() {
        for (name, wgsl) in builtin::all_builtins() {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }

    #[test]
    fn builtin_entry_points_survive_lowering() {
        for (name, source, expected) in [
            (
                "HYDROLOGY",
                builtin::HYDROLOGY(),
                &[(Compute, "cs_main")][..],
            ),
            (
                "SURFACE_ACCUMULATION",
                builtin::SURFACE_ACCUMULATION(),
                &[(Compute, "export_height"), (Compute, "accumulate")][..],
            ),
            (
                "FOLIAGE_CULL_3D",
                builtin::FOLIAGE_CULL_3D(),
                &[
                    (Compute, "cs_count"),
                    (Compute, "cs_scan"),
                    (Compute, "cs_main"),
                ][..],
            ),
            (
                "FOLIAGE_3D",
                builtin::FOLIAGE_3D(),
                &[
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                    (Fragment, "fs_depth_coverage"),
                ][..],
            ),
            (
                "FOLIAGE_TRAIL_3D",
                builtin::FOLIAGE_TRAIL_3D(),
                &[(Compute, "cs_trail")][..],
            ),
            (
                "TERRAIN_3D",
                builtin::TERRAIN_3D(),
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
            ),
            (
                "WATER_3D",
                builtin::WATER_3D(),
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
            ),
            (
                "FFT_OCEAN_3D",
                builtin::FFT_OCEAN_3D(),
                &[
                    (Compute, "init_h0"),
                    (Compute, "evolve_spectrum"),
                    (Compute, "ifft_rows"),
                    (Compute, "ifft_cols"),
                    (Compute, "pack_ocean_maps"),
                    (Compute, "update_foam"),
                ][..],
            ),
            (
                "CLOUDS_NOISE_3D",
                builtin::CLOUDS_NOISE_3D(),
                &[(Compute, "generate_noise"), (Compute, "generate_weather")][..],
            ),
            (
                "CLOUDS_3D",
                builtin::CLOUDS_3D(),
                &[
                    (Compute, "raymarch"),
                    (Compute, "resolve_history"),
                    (Compute, "project_shadow"),
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                ][..],
            ),
            (
                "GODRAYS_3D",
                builtin::GODRAYS_3D(),
                &[
                    (Compute, "raymarch"),
                    (Compute, "resolve_history"),
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                ][..],
            ),
            (
                "FROXEL_INJECT",
                builtin::FROXEL_INJECT(),
                &[(Compute, "cs_main")][..],
            ),
            (
                "FROXEL_LIGHT",
                builtin::FROXEL_LIGHT(),
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
            ),
            (
                "FROXEL_TEMPORAL_INTEGRATE",
                builtin::FROXEL_TEMPORAL_INTEGRATE(),
                &[(Compute, "cs_main")][..],
            ),
            (
                "FROXEL_APPLY",
                builtin::FROXEL_APPLY(),
                &[
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                    (Fragment, "fs_msaa"),
                ][..],
            ),
        ] {
            let module = naga::front::wgsl::parse_str(source).unwrap();
            let capabilities = match name {
                "WATER_3D" => Capabilities::CUBE_ARRAY_TEXTURES,
                "FROXEL_APPLY" => Capabilities::MULTISAMPLED_SHADING,
                _ => Capabilities::empty(),
            };
            Validator::new(ValidationFlags::all(), capabilities)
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
