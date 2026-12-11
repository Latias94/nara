use std::fmt::Write as _;

use naga::{AddressSpace, Binding, BuiltIn, ImageClass, TypeInner};

use super::*;
use crate::material::{MaterialParameterKind, MaterialUniformField, shader::validate_wgsl};
use crate::shader::builtin::{PBR, PBR_FALLBACK_LEAN, PBR_FALLBACK_UNLIT, PBR_TRANSMISSION};

const VERTEX: &str = "
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(vec3f(0.0, 0.5, 0.0), input.world_normal, input.world_tangent);
}
";
const SURFACE: &str = "
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, input.uv0.x), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, 0.5);
}
";
const LIGHTING: &str = "
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * vec3f(0.5);
}
";

fn material(source: &str) -> Result<CompiledMaterial3d, Material3dShaderError> {
    compile_material_3d(source, None, Material3dOptions::default())
}

#[test]
fn naga_rejects_an_invalid_vertex_displacement_return_type() {
    let result = material(
        r"
fn vertex_displace(input: VertexDisplaceInput) -> vec3f {
    return input.world_position;
}
",
    );
    assert!(matches!(result, Err(Material3dShaderError::Invalid(_))));
}

#[test]
fn compiles_each_hook_in_isolation_and_all_three_together_in_every_tier() {
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        for (source, vertex_displace, surface_override, lighting_custom) in [
            (VERTEX.to_owned(), true, false, false),
            (SURFACE.to_owned(), false, true, false),
            (LIGHTING.to_owned(), false, false, true),
            (format!("{VERTEX}{SURFACE}{LIGHTING}"), true, true, true),
        ] {
            let options = Material3dOptions {
                tier,
                ..Default::default()
            };
            let compiled = compile_material_3d(&source, None, options).unwrap();
            assert_eq!(compiled.options(), options);
            assert_eq!(
                compiled.hooks(),
                Material3dHooks {
                    vertex_displace,
                    surface_override,
                    lighting_custom
                }
            );
            assert!(compiled.resource_layout().bindings().is_empty());
        }
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_fragment_hooks_accept_time_and_per_instance_values_on_every_tier() {
    use crate::shader::WeslSource;

    let source = r"
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let alpha = clamp(input.instance_custom.a + input.time_seconds, 0.0, 1.0);
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, alpha), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color + input.instance_custom.rgb * input.time_seconds;
}
";
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let compiled = compile_material_3d_wesl(
            WeslSource::new("animated.3d.wesl", source),
            None,
            Material3dOptions {
                tier,
                ..Default::default()
            },
            |_, _| unreachable!(),
        )
        .unwrap();
        assert!(compiled.hooks().surface_override && compiled.hooks().lighting_custom);
    }
}

#[test]
fn requires_a_recognized_hook_and_ignores_names_in_comments() {
    let missing =
        material("// fn lighting_custom()\n/* /* fn vertex_displace() */ fn surface_override() */");
    assert!(
        matches!(missing, Err(Material3dShaderError::Invalid(message)) if message.contains("at least one"))
    );
    let with_comments = format!(
        "/* fn vertex_displace */ // fn surface_override\u{2028}{}",
        LIGHTING.replace("fn lighting_custom", "fn /* hook */ lighting_custom")
    );
    let compiled = material(&with_comments).unwrap();
    assert_eq!(
        compiled.hooks(),
        Material3dHooks {
            lighting_custom: true,
            ..Default::default()
        }
    );
    assert!(material(&LIGHTING.replace("LightingCustomInput", "VertexDisplaceInput")).is_err());
}

#[test]
fn lighting_only_material_cannot_shadow_stock_mask_sampling() {
    let options = Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        ..Default::default()
    };
    for (name, declaration) in [
        (
            "textureSample",
            "fn textureSample(image: texture_2d<f32>, filter_sampler: sampler, uv: vec2f) -> vec4f { return vec4f(0.0); }",
        ),
        ("base_image", "var<private> base_image: f32;"),
        ("vec3f", "alias vec3f = vec3<f32>;"),
    ] {
        let source = format!("\n{declaration}\n{LIGHTING}");
        let error = compile_material_3d(&source, None, options).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("reserved") && message.contains(name),
            "{message}"
        );
        assert!(message.contains("WGSL line 2, column "), "{message}");
    }
}

#[test]
fn rejects_authored_discard_even_in_unused_or_transitive_helpers() {
    let helper = "
fn reject(uv: vec2f) -> vec3f {
    if uv.x > 0.5 { discard; }
    return vec3f(1.0);
}
";
    for source in [
        format!("{helper}{LIGHTING}"),
        format!("{helper}{}", LIGHTING.replace("input.shaded_color * vec3f(0.5)", "reject(input.uv0)")),
        VERTEX.replace("return VertexDisplacement", "if input.uv0.x > 0.5 { discard; }\nreturn VertexDisplacement"),
        LIGHTING.replace("return input.shaded_color", "clip_lod(Varyings(vec4f(0.0), vec3f(0.0), vec3f(0.0), vec4f(0.0), vec4f(0.0), vec4f(0.0), 0u, vec3f(0.0)));\nreturn input.shaded_color"),
    ] {
        assert!(matches!(material(&source), Err(Material3dShaderError::FragmentDiscard { .. })));
    }
}

#[test]
fn validates_padding_and_partitions_compiled_identity() {
    for padding in [-0.125, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            compile_material_3d(
                LIGHTING,
                None,
                Material3dOptions {
                    vertex_bounds_padding: padding,
                    ..Default::default()
                }
            ),
            Err(Material3dShaderError::InvalidVertexBoundsPadding)
        ));
    }
    let normal = material(VERTEX).unwrap();
    let padded = compile_material_3d(
        VERTEX,
        None,
        Material3dOptions {
            vertex_bounds_padding: 0.5,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(padded.options().vertex_bounds_padding, 0.5);
    assert_eq!(normal.source(), padded.source());
    assert_ne!(normal.digest(), padded.digest());
    assert_eq!(normal.digest(), material(VERTEX).unwrap().digest());
}

#[test]
fn layout_tiers_accept_exact_texture_sampler_and_storage_budgets() {
    for (tier, textures, samplers) in [
        (MaterialLayoutTier::FullPbr, 2, 7),
        (MaterialLayoutTier::LeanPbr, 6, 9),
        (MaterialLayoutTier::UnlitCustom, 15, 15),
    ] {
        for uses_scene_color in [false, true] {
            let options = Material3dOptions {
                tier,
                uses_scene_color,
                ..Default::default()
            };
            let scene_slots = usize::from(uses_scene_color);
            let exact = binding_source(textures - scene_slots, samplers - scene_slots);
            let material = compile_material_3d(&exact, None, options).unwrap();
            let bindings = material.resource_layout().bindings();
            assert_eq!(bindings.len(), textures + samplers + 1);
            assert_eq!(
                bindings[0],
                Material3dBinding {
                    binding: 1,
                    kind: Material3dBindingKind::Storage { min_size: 16 }
                }
            );
            if uses_scene_color {
                assert_eq!(bindings[1].kind, Material3dBindingKind::SceneColorImage);
                assert_eq!(bindings[2].kind, Material3dBindingKind::SceneColorSampler);
            }
            for (over, kind, max) in [
                (
                    binding_source(textures + 1 - scene_slots, samplers - scene_slots),
                    "sampled textures",
                    textures,
                ),
                (
                    binding_source(textures - scene_slots, samplers + 1 - scene_slots),
                    "samplers",
                    samplers,
                ),
            ] {
                assert!(matches!(
                    compile_material_3d(&over, None, options),
                    Err(Material3dShaderError::BindingBudget { tier: got, resource, max: limit, count })
                        if got == tier && resource == kind && limit == max && count == max + 1
                ));
            }
        }
    }
}

fn binding_source(textures: usize, samplers: usize) -> String {
    let mut source = format!(
        "\
        @group(3) @binding(1) var<storage, read> material_storage: array<vec3f>;\n\
        {LIGHTING}"
    );
    for texture in 0..textures {
        writeln!(
            source,
            "@group(3) @binding({}) var custom_texture_{texture}: texture_2d<f32>;",
            4 + texture
        )
        .unwrap();
    }
    for sampler in 0..samplers {
        writeln!(
            source,
            "@group(3) @binding({}) var custom_sampler_{sampler}: sampler;",
            4 + textures + sampler
        )
        .unwrap();
    }
    source
}

#[test]
fn reflects_storage_sampled_arrays_and_uniforms_and_permits_vertex_reads() {
    let shader = "
@group(3) @binding(6) var custom_sampler: sampler;
@group(3) @binding(5) var custom_array: texture_2d_array<f32>;
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
fn deformation(uv: vec2f) -> vec3f {
    return textureSampleLevel(custom_array, custom_sampler, uv, 0, 0.0).rgb
        + textureLoad(custom_array, vec2i(0), 1, 0).rgb;
}
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let pos = material_storage[0u].xyz + deformation(input.uv0) * material_parameters.amount;
    return VertexDisplacement(pos, input.world_normal, input.world_tangent);
}
";
    let typed = MaterialParameterLayout::new(
        vec![MaterialUniformField::new("height", "amount", MaterialParameterKind::F32, 0).unwrap()],
        4,
    )
    .unwrap();
    let generated = compile_material_3d(shader, Some(&typed), Default::default()).unwrap();
    let reflected = material(&format!(
        "struct MaterialParameters {{ amount: f32, }}\n\
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;\n{shader}"
    ))
    .unwrap();
    let bindings = generated.resource_layout().bindings();
    assert_eq!(generated.resource_layout(), reflected.resource_layout());
    assert_eq!(
        bindings
            .iter()
            .map(|entry| (entry.binding, entry.kind))
            .collect::<Vec<_>>(),
        [
            (0, Material3dBindingKind::Uniform { min_size: 4 }),
            (1, Material3dBindingKind::Storage { min_size: 16 }),
            (5, Material3dBindingKind::Texture2dArray),
            (6, Material3dBindingKind::Sampler),
        ]
    );
    assert!(matches!(
        material(
            &shader
                .replace("uv, 0, 0.0", "uv, 0, vec2f(0.0), vec2f(0.0)")
                .replace("textureSampleLevel", "textureSampleGrad")
                .replace("material_parameters.amount", "1.0")
        ),
        Err(Material3dShaderError::VertexSampling { .. })
    ));
}

#[test]
fn rejects_unbindable_extra_resource_declarations_even_when_unused() {
    for declaration in [
        "@group(2) @binding(30) var blocked: texture_2d<f32>;",
        "@group(4) @binding(0) var blocked: texture_2d<f32>;",
        "@group(3) @binding(1) var<storage, read_write> material_storage: array<u32>;",
        "@group(3) @binding(4) var<storage, read> extra: array<u32>;",
        "@group(3) @binding(4) var<uniform> extra: vec4f;",
        "@group(3) @binding(1) var<storage, read> material_storage: array<vec4f, 8388609>;",
        "@group(3) @binding(2) var scene_color_image: texture_2d<f32>;",
        "@group(3) @binding(3) var scene_color_sampler: sampler;",
        "@group(3) @binding(4) var blocked: texture_storage_2d<rgba8unorm, write>;",
        "@group(3) @binding(4) var blocked: texture_2d<i32>;",
        "@group(3) @binding(4) var blocked: texture_depth_2d;",
        "@group(3) @binding(4) var blocked: sampler_comparison;",
        "@group(3) @binding(1000) var blocked: texture_2d<f32>;",
    ] {
        let result = material(&format!("{declaration}{LIGHTING}"));
        assert!(
            matches!(
                result,
                Err(Material3dShaderError::BindingGroup { .. }
                    | Material3dShaderError::InvalidBinding { .. })
            ),
            "{declaration}: {result:?}"
        );
    }
    let duplicate = format!(
        "@group(3) @binding(4) var first_map: texture_2d<f32>;\
         @group(3) @binding(4) var second_map: texture_2d<f32>;{LIGHTING}"
    );
    assert!(matches!(
        material(&duplicate),
        Err(Material3dShaderError::InvalidBinding { binding: 4, .. })
    ));
}

#[test]
fn stage_access_matches_depth_shadow_and_main_layouts() {
    let options = Material3dOptions {
        uses_scene_color: true,
        ..Default::default()
    };
    for binding_expression in [
        "vec3f(textureLoad(scene_color_image, vec2i(0), 0).x)",
        "view.eye.xyz",
        "vec3f(f32(instance_draws[0]))",
    ] {
        let source = VERTEX.replace("vec3f(0.0, 0.5, 0.0)", binding_expression);
        assert!(
            matches!(
                compile_material_3d(&source, None, options),
                Err(Material3dShaderError::HookResource {
                    hook: "vertex_displace",
                    ..
                })
            ),
            "{binding_expression}"
        );
    }
    let sampler = format!(
        "@group(3) @binding(4) var custom_image: texture_2d<f32>;\n{}",
        VERTEX.replace(
            "vec3f(0.0, 0.5, 0.0)",
            "textureSampleLevel(custom_image, scene_color_sampler, input.uv0, 0.0).rgb"
        )
    );
    let lean_scene_color = Material3dOptions {
        tier: MaterialLayoutTier::LeanPbr,
        uses_scene_color: true,
        ..Default::default()
    };
    assert!(matches!(
        compile_material_3d(&sampler, None, lean_scene_color),
        Err(Material3dShaderError::HookResource {
            hook: "vertex_displace",
            binding: 3,
            ..
        })
    ));
    let unavailable_to_surface = SURFACE.replace("input.base_color.rgb", "view.eye.xyz");
    assert!(matches!(
        material(&unavailable_to_surface),
        Err(Material3dShaderError::HookResource {
            hook: "surface_override",
            ..
        })
    ));
    let reads_scene_color = SURFACE.replace(
        "input.uv0.x",
        "textureLoad(scene_color_image, vec2i(0), 0).a",
    );
    assert!(matches!(
        compile_material_3d(&reads_scene_color, None, options),
        Err(Material3dShaderError::HookResource {
            hook: "surface_override",
            binding: 2,
            ..
        })
    ));
    let uses_scene_color_sampler = SURFACE.replace(
        "input.uv0.x",
        "textureSampleLevel(base_image, scene_color_sampler, input.uv0, 0.0).a",
    );
    assert!(matches!(
        compile_material_3d(&uses_scene_color_sampler, None, options),
        Err(Material3dShaderError::HookResource {
            hook: "surface_override",
            binding: 3,
            ..
        })
    ));
    let lighting = LIGHTING.replace(
        "input.shaded_color * vec3f(0.5)",
        "textureSampleLevel(scene_color_image, scene_color_sampler, clamp_scene_color_uv(input.screen_uv), 0.0).rgb
            + lights[0u].radiance + view.ambient.rgb + ibl_sky(input.world_normal)",
    );
    for tier in [MaterialLayoutTier::FullPbr, MaterialLayoutTier::LeanPbr] {
        compile_material_3d(&lighting, None, Material3dOptions { tier, ..options }).unwrap();
    }
    assert!(material(&lighting).is_err());
}

#[test]
fn material_hooks_require_error_level_derivative_uniformity() {
    let divergent = LIGHTING.replace(
        "return input.shaded_color",
        "if input.uv0.x > 0.0 { return vec3f(dpdx(input.uv0.x)); }\n    return input.shaded_color",
    );
    for severity in ["off", "info", "warning"] {
        let source = format!("@diagnostic({severity}, derivative_uniformity){divergent}");
        let error = material(&source).unwrap_err();
        assert!(
            error.to_string().contains("derivative_uniformity"),
            "{error}"
        );
    }
    let source = format!("@diagnostic(error, derivative_uniformity){LIGHTING}");
    material(&source).unwrap();
}

#[test]
fn allows_implicit_sampling_in_uniform_material_and_view_branches() {
    let source = r"
struct MaterialParameters { enabled: u32, }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
@group(3) @binding(4) var custom_map: texture_2d<f32>;
@group(3) @binding(5) var custom_sampler: sampler;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    if material_parameters.enabled == 1u && view.eye.w > 0.0 {
        return textureSample(custom_map, custom_sampler, input.uv0).rgb + vec3f(dpdx(input.uv0.x));
    }
    return input.shaded_color;
}
";
    material(source).unwrap();
    let divergent = source.replace("view.eye.w > 0.0", "input.uv0.x > 0.0");
    assert!(
        matches!(material(&divergent), Err(Material3dShaderError::Invalid(diagnostic)) if diagnostic.contains("textureSample"))
    );
}

#[test]
fn hook_resources_are_reachable_from_the_expected_passes() {
    let source = format!(
        "struct MaterialParameters {{ alpha: f32, }}\n\
         @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;\n\
         @group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;\n{}\n{}\n{}",
        VERTEX.replace("vec3f(0.0, 0.5, 0.0)", "material_storage[0].xyz"),
        SURFACE.replace("input.uv0.x", "material_parameters.alpha"),
        LIGHTING.replace(
            "input.shaded_color * vec3f(0.5)",
            "textureLoad(scene_color_image, vec2i(0), 0).rgb"
        ),
    );
    let compiled = compile_material_3d(
        &source,
        None,
        Material3dOptions {
            uses_scene_color: true,
            ..Default::default()
        },
    )
    .unwrap();
    let module = parse_wgsl(compiled.source()).unwrap();
    let info = validate_wgsl(&module, compiled.source()).unwrap();
    for (index, entry) in module.entry_points.iter().enumerate() {
        let entry_info = info.get_entry_point(index);
        let mut used: Vec<_> = module
            .global_variables
            .iter()
            .filter_map(|(handle, global)| {
                let binding = global.binding.as_ref()?;
                (binding.group == 3 && !entry_info[handle].is_empty()).then_some(binding.binding)
            })
            .collect();
        used.sort_unstable();
        let expected: &[u32] = match entry.name.as_str() {
            "vs_mesh" | "vs_shadow" => &[1],
            "fs_opaque" | "fs_opaque_lod" | "fs_mask" | "fs_mask_lod" | "fs_blend"
            | "fs_blend_lod" => &[0, 2],
            "fs_shadow_mask"
            | "fs_depth_mask"
            | "fs_depth_mask_lod"
            | "fs_outline_mask"
            | "fs_outline_mask_lod"
            | "fs_outline_blend"
            | "fs_outline_blend_lod" => &[0],
            _ => &[],
        };
        assert_eq!(used, expected, "{}", entry.name);
    }
}

#[test]
fn stock_variants_keep_default_limits_shared_coverage_and_invariant_projection() {
    for (source, tier) in [
        (PBR, MaterialLayoutTier::FullPbr),
        (PBR_TRANSMISSION, MaterialLayoutTier::FullPbr),
        (PBR_FALLBACK_FULL, MaterialLayoutTier::FullPbr),
        (PBR_FALLBACK_LEAN, MaterialLayoutTier::LeanPbr),
        (PBR_FALLBACK_UNLIT, MaterialLayoutTier::UnlitCustom),
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = validate_wgsl(&module, source).unwrap();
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
            if matches!(name, "vs_mesh" | "vs_shadow") {
                let output = entry.function.result.as_ref().unwrap();
                let TypeInner::Struct { members, .. } = &module.types[output.ty].inner else {
                    panic!()
                };
                assert_eq!(members.len(), 8);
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
            ) {
                let view_bindings: Vec<_> = module
                    .global_variables
                    .iter()
                    .filter(|(handle, _)| !entry_info[*handle].is_empty())
                    .filter_map(|(_, global)| {
                        let binding = global.binding.as_ref()?;
                        (binding.group == 0).then_some((binding.binding, global.space))
                    })
                    .collect();
                // Parallax follows the light projection in shadow maps and the view elsewhere.
                let expected: &[_] = match (tier, name) {
                    (MaterialLayoutTier::FullPbr, "fs_shadow_mask") => {
                        &[(6, AddressSpace::Uniform)]
                    }
                    (MaterialLayoutTier::FullPbr, _) => &[(0, AddressSpace::Uniform)],
                    _ => &[],
                };
                assert_eq!(view_bindings, expected, "{name}");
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
                        MaterialLayoutTier::LeanPbr => [2, 7, slots + 5, slots + 2],
                        MaterialLayoutTier::FullPbr if source == PBR_TRANSMISSION => [3, 7, 14, 9],
                        MaterialLayoutTier::FullPbr => [2, 7, 14, 9],
                    }
                );
            }
        }
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_preserves_import_paths_for_type_and_uniformity_errors() {
    const ENTRY: &str = "shaders/custom.3d.wesl";
    const HELPER: &str = "shaders/helper.wesl";
    let root = "
import package::shaders::helper::shade_external;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return shade_external(input.uv0);
}
";
    let correct = |path: &str, _: usize| {
        assert_eq!(path, HELPER);
        Ok("\nfn shade_external(uv: vec2f) -> vec3f { return vec3f(uv, 1.0); }".to_owned())
    };
    compile_material_3d_wesl(
        WeslSource::new(ENTRY, root),
        None,
        Default::default(),
        correct,
    )
    .unwrap();
    for (helper, expected) in [
        (
            "\nfn shade_external(uv: vec2f) -> vec3f { return uv.missing; }",
            "2:",
        ),
        (
            "\nfn shade_external(uv: vec2f) -> vec3f {\n\
            if uv.x > 0.5 {\n\
                return vec3f(dpdx(uv.x));\n\
            }\n\
            return vec3f(0.0);\n\
        }",
            "4:",
        ),
    ] {
        let error = compile_material_3d_wesl(
            WeslSource::new(ENTRY, root),
            None,
            Default::default(),
            |path, _| {
                assert_eq!(path, HELPER);
                Ok(helper.to_owned())
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains(&format!("{HELPER}:{expected}")),
            "{error}"
        );
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_reflects_imported_parameter_types_and_storage_bindings() {
    const ENTRY: &str = "shaders/custom.3d.wesl";
    const LIBRARY: &str = "shaders/parameters.wesl";
    let source = "
import super::parameters::{MaterialParameters, material_storage};
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * material_parameters.tint + material_storage[0].xyz;
}";
    let compiled = compile_material_3d_wesl(
        WeslSource::new(ENTRY, source),
        None,
        Default::default(),
        |path, _| {
            assert_eq!(path, LIBRARY);
            Ok("struct MaterialParameters { tint: vec3f }
                @group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;"
                .to_owned())
        },
    )
    .unwrap();
    assert_eq!(
        compiled.resource_layout().bindings(),
        [
            Material3dBinding {
                binding: 0,
                kind: Material3dBindingKind::Uniform { min_size: 16 }
            },
            Material3dBinding {
                binding: 1,
                kind: Material3dBindingKind::Storage { min_size: 16 }
            },
        ]
    );
    assert_eq!(
        compiled.parameter_layout().unwrap().fields()[0].name(),
        "tint"
    );
    let asset = Material3dShaderAsset::from_compiled(compiled);
    Material3dShaderAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap();
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_reports_the_imported_discard_and_vertex_sample_sites() {
    const IMPORT: &str = "import super::helper::read_hook;\n";
    for (hook, helper, location, reason) in [
        (
            LIGHTING.replace("input.shaded_color * vec3f(0.5)", "read_hook(input.uv0)"),
            "fn read_hook(uv: vec2f) -> vec3f {\n    if uv.x > 0.0 {\n        discard;\n    }\n    return vec3f(uv, 1.0);\n}",
            "shaders/helper.wesl:3:9",
            "cannot discard",
        ),
        (
            VERTEX.replace("vec3f(0.0, 0.5, 0.0)", "read_hook(input.uv0)"),
            "@group(3) @binding(4) var image: texture_2d<f32>;\n@group(3) @binding(5) var filter_sampler: sampler;\nfn read_hook(uv: vec2f) -> vec3f {\n    return textureSample(image, filter_sampler, uv).xyz;\n}",
            "shaders/helper.wesl:4:12",
            "textureSampleLevel or textureLoad",
        ),
    ] {
        let source = format!("{IMPORT}{hook}");
        let error = compile_material_3d_wesl(
            WeslSource::new("shaders/custom.3d.wesl", &source),
            None,
            Default::default(),
            |path, _| {
                assert_eq!(path, "shaders/helper.wesl");
                Ok(helper.to_owned())
            },
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(location) && message.contains(reason),
            "{message}"
        );
    }
}

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn coverage_clamps_finite_values_and_replaces_non_finite_values() {
    use std::{sync::mpsc, time::Duration};
    use wgpu::util::DeviceExt as _;

    let gpu = crate::gpu::GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let adapter = gpu.adapter().get_info();
    println!(
        "Coverage readback on {:?} ({})",
        adapter.backend, adapter.name
    );
    let probe = r"
        @group(0) @binding(31) var<storage, read_write> samples: array<vec4u>;
        @compute @workgroup_size(1)
        fn coverage_probe(@builtin(global_invocation_id) id: vec3u) {
            let value = bitcast<f32>(samples[id.x].x);
            samples[id.x].y = bitcast<u32>(coverage_value(value, 0.0));
            samples[id.x].z = bitcast<u32>(coverage_value(value, 1.0));
        }
    ";
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("coverage clamp probe"),
        source: wgpu::ShaderSource::Wgsl(format!("{PBR_FALLBACK_UNLIT}\n{probe}").into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: Some("coverage_probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let cases = [
        (0x7fc0_0001, 0.0f32, 1.0f32), // NaN with a payload
        (0xff80_0001, 0.0, 1.0),       // negative NaN
        (f32::INFINITY.to_bits(), 0.0, 1.0),
        (f32::NEG_INFINITY.to_bits(), 0.0, 1.0),
        ((-0.5f32).to_bits(), 0.0, 0.0),
        (0.5f32.to_bits(), 0.5, 0.5),
        (1.5f32.to_bits(), 1.0, 1.0),
    ];
    let samples = cases.map(|(bits, _, _)| [bits, 0, 0, 0]);
    let values = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: None,
        contents: bytemuck::cast_slice(&samples),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: values.size(),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 31,
            resource: values.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(cases.len() as u32, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&values, 0, &readback, 0, Some(values.size()));
    let submission = gpu.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        sender.send(result).unwrap()
    });
    let timeout = Duration::from_secs(10);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(timeout),
        })
        .unwrap();
    receiver.recv_timeout(timeout).unwrap().unwrap();
    let mapped = slice.get_mapped_range().unwrap();
    let actual = bytemuck::cast_slice::<_, [u32; 4]>(&mapped);
    assert_eq!(
        actual,
        &cases.map(|(bits, alpha, cutoff)| [bits, alpha.to_bits(), cutoff.to_bits(), 0])
    );
}
