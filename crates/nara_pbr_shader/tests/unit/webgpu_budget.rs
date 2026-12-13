use crate::{
    Material3dOptions, MaterialLayoutTier, binding_budget::assert_webgpu_core, builtin,
    compile_material_3d,
};

#[test]
fn webgpu_core_pbr_binding_budget() {
    for &(name, source) in builtin::ALL_BUILTINS {
        if name.starts_with("PBR_MATERIAL_") || name.starts_with("PBR_VIEW_") {
            // These bases are linked with hooks in the material matrix below.
            continue;
        }
        print_counts(name, source, false);
        if name.starts_with("PBR_TRANSMISSION") {
            let module = naga::front::wgsl::parse_str(source).unwrap();
            assert!(module.global_variables.iter().all(|(_, var)| {
                var.binding
                    .as_ref()
                    .is_none_or(|binding| binding.group != 0 || binding.binding != 14)
            }));
        }
    }
    for (tier, max_textures, max_samplers) in [
        (MaterialLayoutTier::FullPbr, 2, 7),
        (MaterialLayoutTier::LeanPbr, 6, 9),
        (MaterialLayoutTier::UnlitCustom, 15, 15),
    ] {
        for use_scene in [false, true] {
            for wind in [false, true] {
                let authored = max_material(
                    max_textures - u32::from(use_scene),
                    max_samplers - u32::from(use_scene),
                    wind,
                );
                let material = compile_material_3d(
                    &authored,
                    None,
                    Material3dOptions {
                        tier,
                        uses_scene_color: use_scene,
                        ..Default::default()
                    },
                )
                .unwrap();
                for cloud in [false, true] {
                    let name = format!("{tier:?} cloud={cloud} wind={wind} scene={use_scene}");
                    print_counts(&name, &material.gpu_source(cloud), true);
                }
            }
        }
    }
}

fn print_counts(name: &str, source: &str, material: bool) {
    for (entry, counts) in assert_webgpu_core(name, source, material) {
        eprintln!("{entry} {counts:?}");
    }
}

fn max_material(textures: u32, samplers: u32, wind: bool) -> String {
    use std::fmt::Write as _;
    let mut shader = "
        struct MaterialParameters { tint: vec4f }
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
        @group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return input.shaded_color * material_parameters.tint.rgb + material_storage[0].rgb;
        }
    "
    .to_owned();
    if wind {
        shader.push_str("
            fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
                let wind = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).r;
                return VertexDisplacement(vec3f(wind, 0.0, 0.0), input.world_normal, input.world_tangent);
            }
        ");
    }
    for i in 0..textures {
        writeln!(
            shader,
            "@group(3) @binding({}) var material_image_{i}: texture_2d<f32>;",
            4 + i
        )
        .unwrap();
    }
    for i in 0..samplers {
        writeln!(
            shader,
            "@group(3) @binding({}) var material_sampler_{i}: sampler;",
            4 + textures + i
        )
        .unwrap();
    }
    shader
}
