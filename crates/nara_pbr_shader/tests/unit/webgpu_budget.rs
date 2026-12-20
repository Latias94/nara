use crate::{
    Material3dOptions, MaterialLayoutTier, binding_budget::assert_webgpu_core, builtin,
    compile_material_3d,
};

#[test]
fn webgpu_core_weighted_oit() {
    for stock in [
        builtin::PBR(),
        builtin::PBR_NO_CLOUD(),
        builtin::PBR_LEAN(),
        builtin::PBR_LEAN_NO_CLOUD(),
    ] {
        let (prefix, source) =
            crate::replay::append_source(stock, "nara_surface_", builtin::oit_material());
        let entries = assert_webgpu_core("oit", &source, false);
        for suffix in ["fs_blend", "fs_blend_lod"] {
            let name = format!("oit/{prefix}{suffix}");
            assert!(entries.iter().any(|(id, _)| id == &name), "{name}");
        }
    }
    let entries = assert_webgpu_core("oit", builtin::OIT_COMPOSITE(), false);
    assert!(entries.contains(&("oit/fs_composite".to_owned(), [2, 1, 0, 0, 0])));
}

#[test]
fn webgpu_core_pbr_binding_budget() {
    for (name, source) in builtin::all_builtins() {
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
        (MaterialLayoutTier::LeanPbr, 5, 9),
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

#[test]
fn webgpu_core_full_pbr_detail_uses_the_stock_scalar_atlas() {
    use naga::TypeInner;
    assert_eq!(crate::binding_budget::WEBGPU_CORE, [16, 16, 8, 4, 12]);
    let compiled = compile_material_3d(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
        None,
        Material3dOptions {
            uses_scene_color: true,
            ..Default::default()
        },
    )
    .unwrap();
    for cloud in [false, true] {
        let source = compiled.gpu_source(cloud);
        let module = naga::front::wgsl::parse_str(&source).unwrap();
        // These lobes and the detail flags are runtime branches of the same FullPbr shader.
        for function in [
            "authored_detail",
            "parallax_depth",
            "coat_layer",
            "sheen_layer",
            "transmit_scene",
        ] {
            assert!(
                module.functions.iter().any(|(_, f)| f
                    .name
                    .as_deref()
                    .is_some_and(|name| name.ends_with(function))),
                "{function}"
            );
        }
        let mut bindings: Vec<_> = module
            .global_variables
            .iter()
            .filter_map(|(_, var)| {
                var.binding
                    .as_ref()
                    .filter(|b| b.group == 2)
                    .map(|b| b.binding)
            })
            .collect();
        bindings.sort_unstable();
        assert_eq!(bindings, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 15, 16, 17]);
        let surface = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some("SurfaceData"))
            .unwrap()
            .1;
        let TypeInner::Struct { span, ref members } = surface.inner else {
            panic!()
        };
        assert_eq!(span, 960);
        assert_eq!(members.last().unwrap().offset, 920);
        assert_webgpu_core("full_detail", &source, true);
    }
}

#[test]
fn webgpu_core_full_pbr_lighting_hooks_reuse_all_stock_bindings() {
    let baseline = compile_material_3d(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
        None,
        Material3dOptions::default(),
    )
    .unwrap();
    let hooks = compile_material_3d(
        "fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
             return DirectLightingOutput(input.stock_diffuse + input.light_radiance * input.shadow_visibility, input.stock_specular);
         }
         fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
             return IndirectLightingOutput(input.stock_diffuse + input.diffuse_irradiance, input.stock_specular + input.specular_radiance);
         }",
        None,
        Material3dOptions::default(),
    ).unwrap();
    for cloud in [false, true] {
        let stock = assert_webgpu_core("full", &baseline.gpu_source(cloud), true);
        let stylized = assert_webgpu_core("full", &hooks.gpu_source(cloud), true);
        assert_eq!(stock, stylized);
        let (_, opaque) = stylized
            .iter()
            .find(|(entry, _)| entry == "full/fs_opaque")
            .unwrap();
        assert_eq!(opaque[..2], [13 + u32::from(cloud), 9]);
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

#[test]
fn pcss_and_triplanar_lower_in_both_stock_pbr_tiers_without_extra_bindings() {
    for name in ["PBR", "PBR_LEAN"] {
        let (_, source) = builtin::all_builtins()
            .into_iter()
            .find(|(id, _)| *id == name)
            .unwrap();
        let counts = assert_webgpu_core(name, source, false);
        assert!(counts.iter().any(|(id, _)| id.ends_with("/fs_opaque")));
        let module = naga::front::wgsl::parse_str(source).unwrap();
        for function in ["pcss_radius", "projection_weights", "projected_coordinates"] {
            assert!(
                module
                    .functions
                    .iter()
                    .any(|(_, f)| f.name.as_deref().is_some_and(|id| id.contains(function))),
                "{name} missing {function}"
            );
        }
        assert!(
            module
                .global_variables
                .iter()
                .all(|(_, var)| var.binding.as_ref().is_none_or(|b| b.group < 4))
        );
    }
}
