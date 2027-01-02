use std::fmt::Write as _;

use super::*;
use nara_render_frame::material::{
    MaterialParameterKind, MaterialUniformField, shader::validate_wgsl,
};

#[path = "material_layout.rs"]
mod layout;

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
const DIRECT: &str = "
fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    return DirectLightingOutput(input.stock_diffuse, input.stock_specular);
}
";
const INDIRECT: &str = "
fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
    return IndirectLightingOutput(input.stock_diffuse, input.stock_specular);
}
";

fn material(source: &str) -> Result<CompiledMaterial3d, ShaderCompileError> {
    compile_material_3d(source, None, Material3dOptions::default())
}

const COVERAGE: &str = "
fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    return input.base_color_alpha * input.instance_custom.x * view.globals.climate_weights.x;
}
";

fn reachable_functions<'a>(
    module: &'a Module,
    entry: &'a naga::EntryPoint,
) -> std::collections::HashSet<&'a str> {
    let mut calls = std::collections::HashSet::new();
    let mut pending = vec![&entry.function];
    while let Some(caller) = pending.pop() {
        visit_statements(&caller.body, &mut |statement, _| {
            if let Statement::Call { function, .. } = statement {
                let callee = &module.functions[*function];
                if calls.insert(callee.name.as_deref().unwrap()) {
                    pending.push(callee);
                }
            }
        });
    }
    calls
}

#[test]
fn shadow_coverage_round_trips_and_skips_surface_maps_only_in_mask_passes() {
    use MaterialLayoutTier::*;
    for tier in [FullPbr, LeanPbr, UnlitCustom] {
        for uses_scene_color in [false, true] {
            let options = Material3dOptions {
                tier,
                uses_scene_color,
                ..Default::default()
            };
            let baseline = compile_material_3d(SURFACE, None, options).unwrap();
            let shader =
                compile_material_3d(&format!("{SURFACE}{COVERAGE}"), None, options).unwrap();
            assert!(!baseline.hooks().shadow_coverage);
            assert!(shader.hooks().shadow_coverage);
            assert_ne!(shader.digest(), baseline.digest());
            assert_eq!(shader.resource_layout(), baseline.resource_layout());
            let bytes = Shader3dAsset::from_compiled(shader.clone())
                .encode_cooked()
                .unwrap();
            let loaded = Shader3dAsset::from_cooked(&bytes).unwrap();
            assert_eq!(loaded.compiled().hooks(), shader.hooks());
            assert_eq!(loaded.compiled().digest(), shader.digest());
            for source in [
                shader.source().to_owned(),
                loaded.compiled().gpu_source(false),
                shader.gpu_source(true),
            ] {
                let module = parse_wgsl(&source).unwrap();
                let info = validate_wgsl(&module, &source).unwrap();
                for name in [
                    "fs_shadow_mask",
                    "fs_depth_mask",
                    "fs_depth_mask_lod",
                    "fs_mask",
                ] {
                    let (index, entry) = module
                        .entry_points
                        .iter()
                        .enumerate()
                        .find(|(_, e)| e.name == name)
                        .unwrap();
                    let fast = name != "fs_mask"
                        && !(name == "fs_shadow_mask" && options.supports_transmission());
                    let calls = reachable_functions(&module, entry);
                    assert_eq!(calls.contains("shadow_coverage"), fast, "{tier:?} {name}");
                    assert_eq!(calls.contains("material_surface"), !fast);
                    assert_eq!(calls.contains("surface_override"), !fast);
                    if fast {
                        let mut slots = Vec::new();
                        for (handle, var) in module.global_variables.iter() {
                            if let Some(binding) = &var.binding
                                && binding.group == 2
                                && !info.get_entry_point(index)[handle].is_empty()
                            {
                                slots.push(binding.binding);
                            }
                        }
                        slots.sort_unstable();
                        // Full PBR also needs its packed height map for parallax.
                        if tier != FullPbr {
                            assert_eq!(slots, [0, 1]);
                        } else {
                            assert_eq!(slots, [0, 1, 10]);
                            assert!(calls.contains("parallax_varyings"));
                            assert!(!calls.contains("mapped_normal"));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn shadow_coverage_enforces_surface_resources_signature_and_discard_rules() {
    let shader = material(&format!(
        "@group(3) @binding(1) var<storage, read> material_storage: array<f32>; {}",
        COVERAGE.replace("input.instance_custom.x", "material_storage[0]")
    ))
    .unwrap();
    assert!(shader.hooks().shadow_coverage && !shader.hooks().surface_override);
    assert_eq!(shader.resource_layout().bindings().len(), 1);
    for bad in [
        "fn shadow_coverage(input: SurfaceOverrideInput) -> f32 { return input.base_color.a; }",
        "fn shadow_coverage(input: ShadowCoverageInput) -> vec3f { return input.world_position; }",
    ] {
        let err = material(bad).unwrap_err();
        assert!(
            matches!(&err, ShaderCompileError::Invalid(message) if message.contains("shadow_coverage")),
            "unexpected error for `{bad}`: {err:?}"
        );
    }
    assert!(matches!(
        material(&COVERAGE.replace("return", "if input.front_facing { discard; } return")),
        Err(ShaderCompileError::FragmentDiscard { .. })
    ));
    for hook in [
        COVERAGE.replace("input.instance_custom.x", "shadow_camera.light_source.x"),
        SURFACE.replace("input.uv0.x", "shadow_camera.light_source.x"),
        VERTEX.replace("0.5", "shadow_camera.light_source.x"),
    ] {
        assert!(matches!(
            material(&hook),
            Err(ShaderCompileError::HookResource {
                group: 0,
                binding: 6,
                ..
            })
        ));
    }
    let scene = COVERAGE.replace(
        "input.base_color_alpha",
        "textureLoad(scene_color_image, vec2i(0), 0).a",
    );
    assert!(matches!(
        compile_material_3d(
            &scene,
            None,
            Material3dOptions {
                uses_scene_color: true,
                ..Default::default()
            }
        ),
        Err(ShaderCompileError::HookResource {
            hook: "shadow_coverage",
            group: 3,
            binding: 2,
            ..
        })
    ));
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
    assert!(matches!(result, Err(ShaderCompileError::Invalid(_))));
}

#[test]
fn signature_probe_ignores_comments_and_newlines_between_fn_and_hook_name() {
    let bad_vertex = material(
        r"
// fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement
fn
vertex_displace(input: VertexDisplaceInput) -> vec3f {
    return input.world_position;
}
",
    );
    assert!(
        matches!(
            &bad_vertex,
            Err(ShaderCompileError::Invalid(message))
                if message.contains("expected fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement")
        ),
        "unexpected diagnostic for vertex_displace: {bad_vertex:?}"
    );

    let bad_coverage = material(
        r"
// fn vertex_displace
// fn shadow_coverage(input: ShadowCoverageInput) -> f32
fn
shadow_coverage(input: SurfaceOverrideInput) -> f32 {
    return input.base_color.a;
}
",
    );
    assert!(
        matches!(
            &bad_coverage,
            Err(ShaderCompileError::Invalid(message))
                if message.contains("expected fn shadow_coverage(input: ShadowCoverageInput) -> f32")
        ),
        "unexpected diagnostic for shadow_coverage: {bad_coverage:?}"
    );
}

#[test]
fn lighting_hook_screen_indirect_and_ao_have_distinct_accessors() {
    assert_eq!(MATERIAL_3D_HOOK_ABI_VERSION, 2);
    let old = material(
        r"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return vec3f(textureLoad(ambient_visibility, vec2i(0), 0).r);
}
",
    );
    assert!(
        matches!(old, Err(ShaderCompileError::Invalid(message)) if message.contains("ambient_visibility"))
    );
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let compiled = compile_material_3d(
            r"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * nara_ambient_occlusion(input) + nara_screen_indirect(input);
}
",
            None,
            Material3dOptions {
                tier,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(compiled.hooks().lighting_custom);
        let source = compiled.gpu_source(false);
        validate_wgsl(&parse_wgsl(&source).unwrap(), &source).unwrap();
    }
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
                    lighting_custom,
                    ..Default::default()
                }
            );
            assert!(compiled.resource_layout().bindings().is_empty());
        }
    }
}

#[test]
fn direct_and_indirect_lighting_hooks_are_independent_and_require_a_lit_tier() {
    for tier in [MaterialLayoutTier::FullPbr, MaterialLayoutTier::LeanPbr] {
        for (source, direct, indirect) in [
            (DIRECT.to_owned(), true, false),
            (INDIRECT.to_owned(), false, true),
            (
                format!("{VERTEX}{SURFACE}{DIRECT}{INDIRECT}{LIGHTING}"),
                true,
                true,
            ),
        ] {
            let compiled = compile_material_3d(
                &source,
                None,
                Material3dOptions {
                    tier,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(compiled.hooks().direct_light_custom, direct);
            assert_eq!(compiled.hooks().indirect_light_custom, indirect);
            assert!(compiled.resource_layout().bindings().is_empty());
            for cloud in [false, true] {
                let gpu = compiled.gpu_source(cloud);
                let module = parse_wgsl(&gpu).unwrap();
                let shade = module
                    .functions
                    .iter()
                    .find_map(|(_, function)| {
                        (function.name.as_deref() == Some("shade_lit")).then_some(function)
                    })
                    .unwrap();
                let mut calls = Material3dHooks::default();
                visit_statements(&shade.body, &mut |statement, _| {
                    if let Statement::Call { function, .. } = statement
                        && let Some(name) = &module.functions[*function].name
                    {
                        calls.record(name);
                    }
                });
                assert_eq!(
                    (calls.direct_light_custom, calls.indirect_light_custom),
                    (direct, indirect)
                );
            }
        }
    }
    let unlit = Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        ..Default::default()
    };
    for source in [DIRECT, INDIRECT] {
        let error = compile_material_3d(source, None, unlit).unwrap_err();
        assert!(
            error.to_string().contains("require a lit material tier"),
            "{error}"
        );
    }
    let bad = INDIRECT.replace("IndirectLightingInput", "DirectLightingInput");
    let err = material(&bad).unwrap_err();
    assert!(
        err.to_string().contains("indirect_light_custom"),
        "unexpected error for `{bad}`: {err:?}"
    );
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_lighting_hooks_and_parameter_layout_round_trip_cooked_abi_v2() {
    use nara_render_frame::shader::WeslSource;

    let source = format!(
        "struct MaterialParameters {{ tint: vec3f }}
         @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
         {DIRECT}
         {}",
        INDIRECT.replace(
            "input.stock_diffuse",
            "input.stock_diffuse * material_parameters.tint"
        ),
    );
    let compiled = compile_material_3d_wesl(
        WeslSource::new("custom.3d.wesl", &source),
        None,
        Default::default(),
        |path, _| panic!("unexpected project import {path}"),
    )
    .unwrap();
    let hooks = compiled.hooks();
    let digest = compiled.digest();
    let encoded = Shader3dAsset::from_compiled(compiled)
        .encode_cooked()
        .unwrap();
    assert_eq!(&encoded[..12], b"NM3S\x01\0\0\0\x02\0\0\0");
    let decoded = Shader3dAsset::from_cooked(&encoded).unwrap();
    assert!(hooks.direct_light_custom && hooks.indirect_light_custom);
    assert_eq!(decoded.compiled().hooks(), hooks);
    assert_eq!(decoded.compiled().digest(), digest);
    assert_eq!(
        decoded.compiled().resource_layout().uniform_size(),
        Some(16)
    );
    assert_eq!(
        decoded.compiled().parameter_layout().unwrap().fields()[0].name(),
        "tint"
    );
    assert_eq!(decoded.encode_cooked().unwrap(), encoded);
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_fragment_hooks_accept_time_and_per_instance_values_on_every_tier() {
    use nara_render_frame::shader::WeslSource;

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
        matches!(missing, Err(ShaderCompileError::Invalid(message)) if message.contains("at least one"))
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
        LIGHTING.replace("return input.shaded_color", "clip_lod(Varyings(vec4f(0.0), vec3f(0.0), vec3f(0.0), vec4f(0.0), vec4f(0.0), vec4f(0.0), vec2u(0u), vec3f(0.0), vec4f(0.0), vec4f(1.0), 0.0));\nreturn input.shaded_color"),
    ] {
        assert!(matches!(material(&source), Err(ShaderCompileError::FragmentDiscard { .. })));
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
            Err(ShaderCompileError::InvalidVertexBoundsPadding)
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
                    Err(ShaderCompileError::BindingBudget { tier: got, resource, max: limit, count })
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
        Err(ShaderCompileError::VertexSampling { .. })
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
                Err(ShaderCompileError::BindingGroup { .. }
                    | ShaderCompileError::InvalidBinding { .. })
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
        Err(ShaderCompileError::InvalidBinding { binding: 4, .. })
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
                Err(ShaderCompileError::HookResource {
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
        Err(ShaderCompileError::HookResource {
            hook: "vertex_displace",
            binding: 3,
            ..
        })
    ));
    let uses_environment =
        SURFACE.replace("input.base_color.rgb", "view.globals.climate_weights.xyz");
    material(&uses_environment).unwrap();
    let unavailable_to_surface =
        SURFACE.replace("input.base_color.rgb", "vec3f(f32(instance_draws[0]))");
    assert!(matches!(
        material(&unavailable_to_surface),
        Err(ShaderCompileError::HookResource {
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
        Err(ShaderCompileError::HookResource {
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
        Err(ShaderCompileError::HookResource {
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
fn lighting_evaluation_hooks_require_explicit_texture_lod_or_gradients() {
    let direct = format!(
        "@group(3) @binding(4) var ramp: texture_2d<f32>;
         @group(3) @binding(5) var ramp_sampler: sampler;
         {}",
        DIRECT.replace(
            "input.stock_diffuse",
            "input.stock_diffuse * textureSample(ramp, ramp_sampler, input.uv0).rgb"
        ),
    );
    let error = material(&direct).unwrap_err().to_string();
    assert!(
        error.contains("textureSample") && error.contains("uniform"),
        "{error}"
    );
    material(&direct.replace(
        "textureSample(ramp, ramp_sampler, input.uv0)",
        "textureSampleLevel(ramp, ramp_sampler, input.uv0, 0.0)",
    ))
    .unwrap();
    let indirect = INDIRECT.replace(
        "input.stock_diffuse",
        "input.stock_diffuse + abs(dpdx(input.world_normal))",
    );
    let error = material(&indirect).unwrap_err().to_string();
    assert!(
        error.contains("dpdx") && error.contains("uniform"),
        "{error}"
    );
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
        matches!(material(&divergent), Err(ShaderCompileError::Invalid(diagnostic)) if diagnostic.contains("textureSample"))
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
            "vs_mesh"
            | "vs_mesh_aux"
            | "vs_mesh_indirect"
            | "vs_mesh_indirect_aux"
            | "vs_shadow"
            | "vs_shadow_aux"
            | "vs_shadow_indirect"
            | "vs_shadow_indirect_aux" => &[1],
            "fs_opaque" | "fs_opaque_lod" | "fs_mask" | "fs_mask_lod" | "fs_blend"
            | "fs_blend_lod" => &[0, 2, 3],
            "fs_shadow_mask"
            | "fs_depth_mask"
            | "fs_depth_mask_lod"
            | "fs_outline_mask"
            | "fs_outline_mask_lod"
            | "fs_outline_blend"
            | "fs_outline_blend_lod"
            | "fs_xray_mask"
            | "fs_xray_mask_lod"
            | "fs_bloom_mask_mask"
            | "fs_bloom_mask_mask_lod"
            | "fs_bloom_mask_blend"
            | "fs_bloom_mask_blend_lod" => &[0],
            _ => &[],
        };
        assert_eq!(used, expected, "{}", entry.name);
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_exposes_the_brdf_helper_without_mounting_internal_pbr_modules() {
    let source = "
import nara::pbr::brdf::direct_brdf;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let normal = vec3f(0.0, 0.0, 1.0);
    return direct_brdf(input.shaded_color, vec3f(0.04), 0.0, 0.5, normal, normal, normal);
}";
    let compile = |text: &str| {
        compile_material_3d_wesl(
            WeslSource::new("materials/custom.3d.wesl", text),
            None,
            Default::default(),
            |_, _| panic!("engine modules must resolve without project reads"),
        )
    };
    let compiled = compile(source).unwrap();
    assert!(compiled.resource_layout().bindings().is_empty());

    for (module, item, result) in [
        ("ibl_bake", "hammersley", "vec3f(hammersley(1u, 2u), 0.0)"),
        ("bindings", "view", "view.ambient.xyz"),
    ] {
        let source = format!(
            "import nara::pbr::{module}::{item};\nfn lighting_custom(input: LightingCustomInput) -> vec3f {{ return {result}; }}"
        );
        let error = compile(&source).unwrap_err().to_string();
        assert!(error.contains(&format!("nara::pbr::{module}")), "{error}");
        assert!(error.contains("not a public Nara shader helper"), "{error}");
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
    let asset = Shader3dAsset::from_compiled(compiled);
    Shader3dAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap();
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

#[test]
fn material_overrides_are_engine_only() {
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let options = Material3dOptions {
            tier,
            ..Default::default()
        };
        let compile =
            |declaration| compile_material_3d(&format!("{declaration} {LIGHTING}"), None, options);
        assert!(matches!(
            compile("override nara_spec_gi: bool = false;"),
            Err(ShaderCompileError::Interface)
        ));
        assert!(matches!(
            compile("override authored: bool = false;"),
            Err(ShaderCompileError::Interface)
        ));
        assert!(matches!(
            compile("const nara_spec_probes = true;"),
            Err(ShaderCompileError::ReservedName { .. })
        ));
        assert!(
            parse_wgsl(compile("").unwrap().source())
                .unwrap()
                .overrides
                .is_empty()
        );
    }
}

#[test]
fn specialization_identifiers_are_reserved_in_every_authored_scope() {
    for declaration in [
        "const authoredFlag = nara_spec_gi;",
        "fn read_flag(nara_spec_probes_: bool) {}",
        "fn sample_flag() -> bool { return nara_spec_area_lights; }",
        "fn local_flag() { let nara_spec_local = 1; }",
    ] {
        assert!(matches!(
            material(&format!("{declaration} {LIGHTING}")),
            Err(ShaderCompileError::ReservedName { .. })
        ));
    }
    assert!(
        material(&format!(
            "/* nara_spec_gi /* nara_spec_more */ */ {LIGHTING} // nara_spec_fog"
        ))
        .is_ok()
    );
    assert!(tokens::specialization_identifier(r#""nara_spec_gi" valid"#).is_none());
}

#[cfg(feature = "shader-wesl")]
#[test]
fn lowered_wesl_cannot_access_engine_specialization() {
    let source = "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(select(0.0, 1.0, nara_spec_gi)); }";
    assert!(matches!(
        compile_material_3d_wesl(
            WeslSource::new("custom.3d.wesl", source),
            None,
            Default::default(),
            |_, _| unreachable!()
        ),
        Err(ShaderCompileError::ReservedName { .. })
    ));
}

#[test]
fn uv0_reads_survive_nm3s_and_ignore_stock_code_and_comments() {
    for (source, expected) in [
        (SURFACE.replace("input.uv0", "input . /* uv */ uv0"), true),
        (format!("/* input.uv0 */ {VERTEX} // input.uv0"), false),
    ] {
        let compiled = material(&source).unwrap();
        assert_eq!(compiled.reads_mesh_uv0(), expected);
        let bytes = Shader3dAsset::from_compiled(compiled)
            .encode_cooked()
            .unwrap();
        assert_eq!(
            Shader3dAsset::from_cooked(&bytes).unwrap().reads_mesh_uv0(),
            expected
        );
    }
}

#[test]
fn hdr_finalization_covers_opaque_mrt_and_blend_but_leaves_oit_radiance_linear() {
    for source in [
        crate::builtin::PBR(),
        crate::builtin::PBR_LEAN(),
        crate::builtin::PBR_TRANSMISSION(),
        crate::builtin::MTOON(),
        crate::builtin::MTOON_OUTLINE(),
    ] {
        let module = parse_wgsl(source).unwrap();
        let compact: String = source.split_whitespace().collect();
        assert!(compact.contains("clamp(saturated,vec3f(0.0),vec3f(65504.0))"));
        assert!(compact.contains("hdr_output(color.rgb/color.a)"));
        assert!(compact.contains("hdr_output(shade_radiance("));
        for entry in &module.entry_points {
            let calls = reachable_functions(&module, entry);
            let color = matches!(
                entry.name.as_str(),
                "fs_opaque"
                    | "fs_mask"
                    | "fs_blend"
                    | "fs_opaque_lod"
                    | "fs_mask_lod"
                    | "fs_blend_lod"
                    | "fs_xray"
                    | "fs_xray_lod"
                    | "fs_xray_mask"
                    | "fs_xray_mask_lod"
                    | "fs_sky"
            );
            assert_eq!(calls.contains("hdr_output"), color, "{}", entry.name);
        }
        let (_, blended) = compact.split_once("fnblended_color(").unwrap();
        let (body, _) = blended.split_once('}').unwrap();
        assert!(body.contains("shade_radiance(") && !body.contains("hdr_output("));
    }
}

#[test]
fn coaxial_ggx_peak_is_finite_before_fp16_saturation() {
    for raw in [
        0.0_f32,
        0.001,
        -1.0,
        0.045,
        1.0,
        2.0,
        f32::NAN,
        f32::INFINITY,
    ] {
        let rough = if raw.is_finite() {
            raw.clamp(0.045, 1.0)
        } else {
            1.0
        };
        let a2 = rough.powi(4);
        for cosine in [0.0_f32, 0.99999994, 1.0, 1.0000001] {
            let h = cosine.clamp(0.0, 1.0);
            let d = (1.0 - h * h).max(0.0) + h * h * a2;
            let peak = a2 / (std::f32::consts::PI * d * d).max(1e-12);
            assert!(peak.is_finite() && peak > 0.0);
            if h == 1.0 && rough == 0.045 {
                assert!(peak > 65504.0);
                assert!((peak * std::f32::consts::PI * a2 - 1.0).abs() < 1e-6);
            }
        }
    }
}

#[test]
fn custom_shadow_hooks_keep_the_displaced_camera_baseline() {
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let hook = SURFACE.replace("input.uv0.x", "input.camera_relative.x");
        let shader = compile_material_3d(
            &hook,
            None,
            Material3dOptions {
                tier,
                ..Default::default()
            },
        )
        .unwrap();
        for source in [shader.source().to_owned(), shader.gpu_source(false)] {
            let compact: String = source.split_whitespace().collect();
            assert!(compact.contains("varying_relative=camera_relative+displaced.world_offset"));
            assert!(compact.contains("SurfaceOverrideInput(input.relative,input.world,"));
            assert!(compact.contains("projection*vec4f(displaced_relative,1.0)"));
            assert!(compact.contains(
                "select(-view.forward.xyz,camera_eye_relative().xyz-relative,view.eye.w!=0.0)"
            ));
        }
    }
}

#[test]
fn impostor_receiver_keeps_blend_live_and_seasons_fragment_only() {
    let product = crate::builtin_octahedral_impostor_material().unwrap();
    for cloud in [false, true] {
        let source = product.compiled().gpu_source(cloud);
        let module = parse_wgsl(&source).unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap();
        let (parameters, _) = module
            .global_variables
            .iter()
            .find(|(_, var)| {
                var.binding
                    == Some(naga::ResourceBinding {
                        group: 3,
                        binding: 0,
                    })
            })
            .unwrap();
        for name in ["vs_mesh", "vs_shadow", "fs_opaque", "fs_blend"] {
            let (index, entry) = module
                .entry_points
                .iter()
                .enumerate()
                .find(|(_, e)| e.name == name)
                .unwrap();
            let stage = info.get_entry_point(index);
            let calls = reachable_functions(&module, entry);
            if entry.stage == naga::ShaderStage::Vertex {
                assert!(calls.contains("impostor_wind"));
                assert!(stage[parameters].is_empty());
            } else {
                assert!(!stage.may_kill);
                assert!(!stage[parameters].is_empty());
                assert!(calls.contains("shadow_receiver_offset"));
                assert_eq!(calls.contains("blended_color"), name == "fs_blend");
            }
        }
    }
}
