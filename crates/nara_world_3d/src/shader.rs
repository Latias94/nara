//! Compiled stock shaders owned by this renderer.

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
pub(crate) fn audit_surface_layout(
    name: &str,
    groups: &[&[wgpu::BindGroupLayoutEntry]],
    expected: [[u32; 5]; 2],
) {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    nara_render_3d::assert_webgpu_core_layout(name, groups);
    let layout = PipelineRequirements::from_bind_group_layouts(groups);
    let actual = [layout.vertex, layout.fragment].map(|c| {
        [
            c.sampled_textures,
            c.samplers,
            c.storage_buffers + c.writable_storage_buffers,
            c.storage_textures + c.writable_storage_textures,
            c.uniform_buffers,
        ]
    });
    assert_eq!(
        actual, expected,
        "{name} vertex and fragment layout budgets"
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn water_replays_share_color_coverage() {
        let src = include_str!("../shaders/world3d/water.wesl");
        for entry in ["fs_main", "fs_reactive", "fs_invalid_motion"] {
            let body = src
                .split_once(&format!("fn {entry}("))
                .unwrap()
                .1
                .split("\n}")
                .next()
                .unwrap();
            assert!(body.contains("discard_uncovered_water(input);"));
        }
    }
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
    fn webgpu_core_temporal_surface_entries() {
        use nara_pbr_shader::binding_budget::assert_webgpu_core;
        let foliage = assert_webgpu_core("grass", builtin::FOLIAGE_3D(), false);
        let water = assert_webgpu_core("water", builtin::WATER_3D(), false);
        let water_reactive = assert_webgpu_core("water_reactive", builtin::WATER_REACTIVE(), false);
        let counts = |name: &str| {
            foliage
                .iter()
                .chain(&water)
                .chain(&water_reactive)
                .find(|(entry, _)| entry == name)
                .unwrap()
                .1
        };
        assert_eq!(counts("grass/vs_velocity"), [2, 2, 2, 0, 1]);
        assert_eq!(counts("grass/fs_velocity"), [0, 0, 0, 0, 1]);
        let reactive = counts("water_reactive/fs_reactive");
        assert_eq!(reactive, [3, 2, 1, 0, 2]);
        assert_eq!(counts("water_reactive/vs_main"), [4, 2, 1, 0, 2]);
        assert_eq!(counts("water/vs_main"), [4, 2, 1, 0, 2]);
        let color = counts("water/fs_main");
        assert!(
            reactive[0] < color[0],
            "mask should skip reflection, refraction, and transient lighting textures"
        );
        assert!(
            reactive
                .into_iter()
                .zip(color)
                .all(|(mask, lit)| mask <= lit)
        );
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
                    (Vertex, "vs_velocity"),
                    (Fragment, "fs_velocity"),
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
                &[
                    (Vertex, "vs_main"),
                    (Fragment, "fs_main"),
                    (Fragment, "fs_depth_coverage"),
                ][..],
            ),
            (
                "WATER_3D",
                builtin::WATER_3D(),
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
            ),
            (
                "WATER_REACTIVE",
                builtin::WATER_REACTIVE(),
                &[
                    (Vertex, "vs_main"),
                    (Fragment, "fs_reactive"),
                    (Fragment, "fs_invalid_motion"),
                ][..],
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
                    (Compute, "downsample_ocean_normal"),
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
                    (Fragment, "fs_reactive"),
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
            // Water-2B
            (
                "WATER_WAKE_SWE",
                builtin::WATER_WAKE_SWE(),
                &[
                    (Compute, "wake_clear_strips"),
                    (Compute, "wake_swe_flux"),
                    (Compute, "wake_swe_height"),
                    (Compute, "wake_pack_readout"),
                ][..],
            ),
            (
                "SHALLOW_WATER_SWE",
                builtin::SHALLOW_WATER_SWE(),
                &[
                    (Compute, "init_fill"),
                    (Compute, "reduce_cfl"),
                    (Compute, "compute_theta"),
                    (Compute, "step_swe"),
                ][..],
            ),
            (
                "SHALLOW_WATER_3D",
                builtin::SHALLOW_WATER_3D(),
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
            ),
            (
                "SHALLOW_WATER_REACTIVE",
                builtin::SHALLOW_WATER_REACTIVE(),
                &[(Vertex, "vs_main"), (Fragment, "fs_reactive")][..],
            ),
            (
                "WATERFALL_3D",
                builtin::WATERFALL_3D(),
                &[(Vertex, "vs_main"), (Fragment, "fs_main")][..],
            ),
            (
                "WATERFALL_REACTIVE",
                builtin::WATERFALL_REACTIVE(),
                &[(Vertex, "vs_main"), (Fragment, "fs_reactive")][..],
            ),
            // Water-2A
            (
                "WATER_CAUSTICS",
                builtin::WATER_CAUSTICS(),
                &[
                    (Compute, "cs_splat"),
                    (Compute, "cs_resolve"),
                    (Vertex, "vs_main"),
                    (Fragment, "fs_project"),
                    (Fragment, "fs_project_msaa"),
                ][..],
            ),
        ] {
            let module = naga::front::wgsl::parse_str(source).unwrap();
            let capabilities = match name {
                "WATER_3D" => Capabilities::CUBE_ARRAY_TEXTURES,
                "FROXEL_APPLY" | "WATER_CAUSTICS" => Capabilities::MULTISAMPLED_SHADING,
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
