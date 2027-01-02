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
        builtin::MTOON(),
        builtin::MTOON_NO_CLOUD(),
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
        if name.contains("BINDLESS") {
            continue;
        }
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

#[test]
fn webgpu_core_stylized_ink_preset_uses_zero_extra_bindings() {
    use crate::StylizedInkMaterialPreset3d;
    let baseline = compile_material_3d(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
        None,
        Material3dOptions::default(),
    )
    .unwrap();
    for preset in [
        StylizedInkMaterialPreset3d::cel_armor(),
        StylizedInkMaterialPreset3d::ink_architecture(),
        StylizedInkMaterialPreset3d::silk_garment(),
    ] {
        let wgsl = preset.compile_wgsl(Material3dOptions::default()).unwrap();
        assert!(wgsl.resource_layout().bindings().is_empty());
        assert!(wgsl.hooks().direct_light_custom);
        assert!(wgsl.hooks().indirect_light_custom);
        for cloud in [false, true] {
            let stock = assert_webgpu_core("stock", &baseline.gpu_source(cloud), true);
            let stylized = assert_webgpu_core("stylized", &wgsl.gpu_source(cloud), true);
            let (_, stock_opaque) = stock
                .iter()
                .find(|(entry, _)| entry == "stock/fs_opaque")
                .unwrap();
            let (_, stylized_opaque) = stylized
                .iter()
                .find(|(entry, _)| entry == "stylized/fs_opaque")
                .unwrap();
            assert_eq!(stock_opaque, stylized_opaque);
            assert!(
                stylized
                    .iter()
                    .any(|(entry, _)| entry == "stylized/fs_xray")
            );
            assert!(
                stylized
                    .iter()
                    .any(|(entry, _)| entry == "stylized/fs_bloom_mask")
            );
        }
        #[cfg(feature = "shader-wesl")]
        {
            let wesl = preset.compile_wesl(Material3dOptions::default()).unwrap();
            assert!(wesl.resource_layout().bindings().is_empty());
            assert!(wesl.hooks().direct_light_custom);
            assert!(wesl.hooks().indirect_light_custom);
            for cloud in [false, true] {
                let entries = assert_webgpu_core("stylized_wesl", &wesl.gpu_source(cloud), true);
                let (_, opaque) = entries
                    .iter()
                    .find(|(entry, _)| entry == "stylized_wesl/fs_opaque")
                    .unwrap();
                assert_eq!(opaque[..2], [13 + u32::from(cloud), 9]);
            }
        }
    }
}

fn print_counts(name: &str, source: &str, material: bool) {
    for (entry, counts) in assert_webgpu_core(name, source, material) {
        if !material && name.starts_with("PBR") && entry.contains("/fs_") {
            assert!(counts[0] <= 14 && counts[2] <= 7, "{entry} {counts:?}");
        }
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

#[test]
fn webgpu_core_mtoon_binding_budget() {
    use core::mem::offset_of;
    use naga::{ShaderStage, TypeInner, valid};

    use crate::{MTOON_PARAMS_SIZE, MToonParams, stock_shader_digest};

    const FRAGMENT_TARGET: [u32; 5] = [14, 10, 7, 2, 4];

    assert_eq!(
        stock_shader_digest(MaterialLayoutTier::MToon),
        *blake3::hash(builtin::MTOON().as_bytes()).as_bytes()
    );
    assert!(
        compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
            None,
            Material3dOptions {
                tier: MaterialLayoutTier::MToon,
                ..Default::default()
            },
        )
        .is_err()
    );

    let variants = [
        ("MTOON", builtin::MTOON(), true, false),
        ("MTOON_NO_CLOUD", builtin::MTOON_NO_CLOUD(), false, false),
        ("MTOON_OUTLINE", builtin::MTOON_OUTLINE(), true, true),
        (
            "MTOON_OUTLINE_NO_CLOUD",
            builtin::MTOON_OUTLINE_NO_CLOUD(),
            false,
            true,
        ),
    ];

    for (name, source, cloud, outline) in variants {
        let entries = assert_webgpu_core(name, source, false);
        assert!(entries.iter().any(|(id, _)| id.ends_with("/vs_mesh")));
        assert!(entries.iter().any(|(id, _)| id.ends_with("/fs_opaque")));
        assert!(entries.iter().any(|(id, _)| id.ends_with("/fs_mask")));
        assert!(entries.iter().any(|(id, _)| id.ends_with("/fs_blend")));
        if !outline {
            assert!(entries.iter().any(|(id, _)| id.ends_with("/fs_bloom_mask")));
            assert!(
                entries
                    .iter()
                    .any(|(id, _)| id.ends_with("/fs_bloom_mask_mask"))
            );
            assert!(
                entries
                    .iter()
                    .any(|(id, _)| id.ends_with("/fs_bloom_mask_blend"))
            );
        }

        for (entry, counts) in &entries {
            eprintln!("{entry} {counts:?}");
            if entry.contains("/fs_") {
                assert!(
                    counts
                        .iter()
                        .zip(FRAGMENT_TARGET)
                        .all(|(&used, max)| used <= max),
                    "{entry}: {counts:?} exceeds MToon fragment target {FRAGMENT_TARGET:?}"
                );
            }
        }

        let module = naga::front::wgsl::parse_str(source).unwrap();
        let validated =
            valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::all())
                .validate(&module)
                .unwrap();

        // Verify exact Group 2 stage isolation: 0..=15 fragment only, 16..=17 vertex only, 18 uniform.
        let mut saw_vs_mesh = false;
        let mut saw_fs_opaque = false;
        for (index, entry) in module.entry_points.iter().enumerate() {
            let info = validated.get_entry_point(index);
            let mut g2: Vec<u32> = module
                .global_variables
                .iter()
                .filter_map(|(handle, var)| {
                    let binding = var.binding.as_ref()?;
                    (binding.group == 2 && !info[handle].is_empty()).then_some(binding.binding)
                })
                .collect();
            g2.sort_unstable();

            if entry.stage == ShaderStage::Fragment {
                assert!(
                    !g2.contains(&16) && !g2.contains(&17),
                    "{name}/{} must not bind vertex-only outline_width slots 16..=17 in fragment stage: {g2:?}",
                    entry.name
                );
            }
            if entry.name == "vs_mesh" {
                saw_vs_mesh = true;
                if outline {
                    assert_eq!(g2, [16, 17, 18], "{name}/vs_mesh group 2 bindings");
                } else {
                    assert!(g2.is_empty(), "{name}/vs_mesh group 2 bindings: {g2:?}");
                }
            }
            if entry.name == "fs_opaque" {
                saw_fs_opaque = true;
                let expected: Vec<u32> = (0..=15).chain([18]).collect();
                assert_eq!(g2, expected, "{name}/fs_opaque group 2 bindings");
                let has_cloud = module.global_variables.iter().any(|(handle, var)| {
                    var.binding
                        .as_ref()
                        .is_some_and(|b| b.group == 0 && b.binding == crate::CLOUD_SHADOW_BINDING)
                        && !info[handle].is_empty()
                });
                assert_eq!(has_cloud, cloud, "{name}/fs_opaque cloud_shadow presence");
            }
        }
        assert!(saw_vs_mesh && saw_fs_opaque, "{name}");

        // Verify WGSL MToonParams struct span and every member offset against Rust MToonParams.
        let mtoon_ty = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some("MToonParams"))
            .expect("MToonParams struct present in WGSL")
            .1;
        let TypeInner::Struct { span, ref members } = mtoon_ty.inner else {
            panic!("MToonParams must be a WGSL struct");
        };
        assert_eq!(span as usize, MTOON_PARAMS_SIZE);
        let expected_offsets = [
            ("base_color", offset_of!(MToonParams, base_color)),
            (
                "shade_color_shift",
                offset_of!(MToonParams, shade_color_shift),
            ),
            ("shading_params", offset_of!(MToonParams, shading_params)),
            ("emissive_normal", offset_of!(MToonParams, emissive_normal)),
            ("matcap_color", offset_of!(MToonParams, matcap_color)),
            ("rim_color_power", offset_of!(MToonParams, rim_color_power)),
            (
                "rim_outline_params",
                offset_of!(MToonParams, rim_outline_params),
            ),
            ("outline_color", offset_of!(MToonParams, outline_color)),
            ("uv_animation", offset_of!(MToonParams, uv_animation)),
            ("flags", offset_of!(MToonParams, flags)),
            ("uv_offset_scale", offset_of!(MToonParams, uv_offset_scale)),
            ("uv_rotations", offset_of!(MToonParams, uv_rotations)),
        ];
        assert_eq!(members.len(), expected_offsets.len());
        for (member, (field, expected_offset)) in members.iter().zip(expected_offsets) {
            assert_eq!(member.name.as_deref(), Some(field));
            assert_eq!(
                member.offset as usize, expected_offset,
                "{name} MToonParams.{field} offset mismatch"
            );
        }
    }

    // Verify MToonParams::to_bytes matches the #[repr(C)] layout cleanly.
    let params = MToonParams::default();
    let bytes = params.to_bytes();
    assert_eq!(bytes.len(), MTOON_PARAMS_SIZE);
    assert_eq!(
        &bytes[..16],
        &[1.0_f32; 4]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>()[..]
    );
}

#[test]
fn webgpu_core_mtoon_replay_extensions_compose_within_budget() {
    const FRAGMENT_TARGET: [u32; 5] = [14, 10, 7, 2, 4];

    // Verify MTOON + oit_material() stays strictly within MToon's fragment target [14, 10, 7, 2, 4].
    for (name, stock) in [
        ("MTOON_OIT", builtin::MTOON()),
        ("MTOON_NO_CLOUD_OIT", builtin::MTOON_NO_CLOUD()),
    ] {
        let (prefix, source) =
            crate::replay::append_source(stock, "nara_surface_", builtin::oit_material());
        let entries = assert_webgpu_core(name, &source, false);
        for suffix in ["fs_blend", "fs_blend_lod"] {
            let id = format!("{name}/{prefix}{suffix}");
            let (_, counts) = entries
                .iter()
                .find(|(entry, _)| entry == &id)
                .unwrap_or_else(|| panic!("missing {id}"));
            eprintln!("{id} {counts:?}");
            assert!(
                counts
                    .iter()
                    .zip(FRAGMENT_TARGET)
                    .all(|(&used, max)| used <= max),
                "{id}: {counts:?} exceeds MToon fragment target {FRAGMENT_TARGET:?}"
            );
        }
    }

    // Verify MTOON exposes the exact shared pass replay ABI required by transparent, normal,
    // opaque MRT, and motion mask extensions in nara_render_3d without depending on SurfaceData.
    const REPLAY_ABI_PROBE: &str = "
        struct nara_surface_MrtProbe {
            @location(0) color: vec4f,
            @location(1) normal: vec4f,
        };
        @fragment
        fn nara_surface_fs_transparent_probe(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
            let g = material_gradients(input);
            clip_lod(input);
            return nara_blend_output(input, blended_color(input, front, g));
        }
        @fragment
        fn nara_surface_fs_mrt_probe(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_MrtProbe {
            let g = material_gradients(input);
            let draw = draws[input.draw_surface.x];
            let surface_index = input.draw_surface.y;
            let mapped = material_varyings(input, surface_index, g, front);
            let surface = material_surface(mapped, input.uv, surface_index, g, front);
            clip_alpha(surface);
            let shaded = shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u);
            return nara_surface_MrtProbe(vec4f(shaded, 1.0), vec4f(surface.world_normal, 1.0));
        }
        @fragment
        fn nara_surface_fs_motion_mask_probe(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec2f {
            clip_alpha(coverage_surface(input, front));
            clip_lod(input);
            return vec2f(0.0);
        }
    ";
    for (name, stock) in [
        ("MTOON_REPLAY", builtin::MTOON()),
        ("MTOON_NO_CLOUD_REPLAY", builtin::MTOON_NO_CLOUD()),
    ] {
        let (_, source) = crate::replay::append_source(stock, "nara_surface_", REPLAY_ABI_PROBE);
        let entries = assert_webgpu_core(name, &source, false);
        for suffix in [
            "nara_surface_fs_transparent_probe",
            "nara_surface_fs_mrt_probe",
            "nara_surface_fs_motion_mask_probe",
        ] {
            let id = format!("{name}/{suffix}");
            let (_, counts) = entries
                .iter()
                .find(|(entry, _)| entry == &id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert!(
                counts
                    .iter()
                    .zip(FRAGMENT_TARGET)
                    .all(|(&used, max)| used <= max),
                "{id}: {counts:?} exceeds MToon fragment target {FRAGMENT_TARGET:?}"
            );
        }
    }
}

#[test]
fn only_native_lean_variants_require_binding_arrays() {
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    let mut count = 0;
    for (name, source) in builtin::all_builtins() {
        if !matches!(name, "PBR_LEAN_BINDLESS" | "PBR_LEAN_BINDLESS_NO_CLOUD") {
            assert!(!source.contains("binding_array"), "{name}");
            continue;
        }
        count += 1;
        assert!(source.contains("wgpu_binding_array"));
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let caps = Capabilities::default()
            | Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY
            | Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY_NON_UNIFORM_INDEXING;
        Validator::new(ValidationFlags::all(), caps)
            .validate(&module)
            .unwrap();
    }
    assert_eq!(count, 2);
}

#[test]
fn core_charges_four_bytes_per_workgroup_boolean() {
    let source = "var<workgroup> flags: array<bool,4096>; @compute @workgroup_size(1) fn run(){ flags[0]=true; }";
    assert_eq!(
        assert_webgpu_core("flags", source, false),
        [("flags/run".into(), [0; 5])]
    );
}

#[test]
#[should_panic(expected = "16400 workgroup bytes")]
fn core_rejects_the_first_boolean_beyond_the_workgroup_limit() {
    assert_webgpu_core(
        "flags",
        "var<workgroup> flags: array<bool,4097>; @compute @workgroup_size(1) fn run(){ flags[0]=true; }",
        false,
    );
}
