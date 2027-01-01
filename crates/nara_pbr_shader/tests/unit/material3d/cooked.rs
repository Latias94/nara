use super::*;

const LIGHTING: &str = "
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color;
}
";
const TYPED_HOOK: &str = "
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * material_parameters.tint;
}
";
const TIER_OFFSET: usize = 12;
const FLAGS_OFFSET: usize = 13;
const PADDING_OFFSET: usize = 14;
const SOURCE_LENGTH_OFFSET: usize = 18;
const AUTHORED_OFFSET: usize = 22;
const PARAMETER_COUNT_OFFSET: usize = 26;

fn material(source: &str) -> Shader3dAsset {
    Shader3dAsset::from_compiled(
        compile_material_3d(source, None, Material3dOptions::default()).unwrap(),
    )
}

fn sign(bytes: &mut Vec<u8>) {
    let digest = blake3::hash(bytes);
    bytes.extend_from_slice(digest.as_bytes());
}

#[test]
fn round_trips_declared_and_reflected_parameters_and_resources() {
    let layout = MaterialParameterLayout::new(
        vec![
            MaterialUniformField::new("surface.tint", "tint", MaterialParameterKind::Vec3, 0)
                .unwrap(),
        ],
        16,
    )
    .unwrap();
    let declarations = "\
        struct MaterialParameters { tint: vec3f, };\n\
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;\n";
    let resources = "\
        @group(3) @binding(1) var<storage, read> material_storage: array<u32>;\n\
        @group(3) @binding(4) var custom_image: texture_2d_array<f32>;\n\
        @group(3) @binding(5) var custom_sampler: sampler;\n";
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        for declared in [None, Some(&layout)] {
            let source = if declared.is_some() {
                format!("{resources}{TYPED_HOOK}")
            } else {
                format!("{declarations}{resources}{TYPED_HOOK}")
            };
            let options = Material3dOptions {
                tier,
                vertex_bounds_padding: 0.5,
                uses_scene_color: tier != MaterialLayoutTier::FullPbr,
            };
            let compiled = compile_material_3d(&source, declared, options).unwrap();
            let shader = Shader3dAsset::from_compiled(compiled);
            let bytes = shader.encode_cooked().unwrap();
            assert_eq!(&bytes[..12], b"NM3S\x01\0\0\0\x02\0\0\0");
            let cooked = Shader3dAsset::from_cooked(&bytes).unwrap();
            assert_eq!(cooked.encode_cooked().unwrap(), bytes);
            let (original, decoded) = (shader.compiled(), cooked.compiled());
            assert_eq!(decoded.source(), original.source());
            assert_eq!(decoded.digest(), original.digest());
            assert_eq!(decoded.options(), options);
            assert_eq!(decoded.hooks(), original.hooks());
            assert_eq!(decoded.resource_layout(), original.resource_layout());
            let expected_bindings = if options.uses_scene_color { 6 } else { 4 };
            assert_eq!(
                decoded.resource_layout().bindings().len(),
                expected_bindings
            );
            let layout = decoded.parameter_layout().unwrap();
            assert_eq!(layout.byte_size(), 16);
            assert_eq!(layout.fields()[0].name(), "tint");
            assert_eq!(layout.fields()[0].kind(), MaterialParameterKind::Vec3);
            assert_eq!(
                layout.fields()[0].id(),
                if declared.is_some() {
                    "surface.tint"
                } else {
                    "field.0"
                }
            );
        }
    }
}

#[test]
fn round_trips_raw_matrix_uniform_and_revalidates_binding_metadata() {
    let shader = material(
        "
        struct MaterialParameters { matrix: mat4x4f }
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return (material_parameters.matrix * vec4f(input.shaded_color, 1.0)).xyz;
        }
    ",
    );
    assert!(shader.compiled().parameter_layout().is_none());
    let bytes = shader.encode_cooked().unwrap();
    let cooked = Shader3dAsset::from_cooked(&bytes).unwrap();
    assert_eq!(cooked.encode_cooked().unwrap(), bytes);
    assert!(cooked.compiled().parameter_layout().is_none());
    assert_eq!(
        cooked.compiled().resource_layout().bindings(),
        [Material3dBinding {
            binding: 0,
            kind: Material3dBindingKind::Uniform { min_size: 64 }
        },]
    );

    let mut generated = bytes[..bytes.len() - blake3::OUT_LEN].to_vec();
    generated[FLAGS_OFFSET] |= GENERATED_PARAMETERS;
    sign(&mut generated);
    assert!(matches!(
        Shader3dAsset::from_cooked(&generated),
        Err(Shader3dAssetError::Format)
    ));

    let mut wrong_size = bytes[..bytes.len() - blake3::OUT_LEN].to_vec();
    let size_offset = PARAMETER_COUNT_OFFSET + 1 + 1 + 4 + 1;
    wrong_size[size_offset..size_offset + 8].copy_from_slice(&16u64.to_le_bytes());
    sign(&mut wrong_size);
    assert!(matches!(
        Shader3dAsset::from_cooked(&wrong_size),
        Err(Shader3dAssetError::Metadata)
    ));
}

#[test]
fn rejects_invalid_envelopes_and_resigned_metadata() {
    use Shader3dAssetError as Error;

    let shader = material(LIGHTING);
    let bytes = shader.encode_cooked().unwrap();
    for len in [0, 4, 12, 26, bytes.len() - 1] {
        assert!(Shader3dAsset::from_cooked(&bytes[..len]).is_err());
    }
    let mut extended = bytes.clone();
    extended.push(0);
    assert!(Shader3dAsset::from_cooked(&extended).is_err());
    assert!(matches!(
        Shader3dAsset::from_cooked(&vec![0; MAX_BYTES + 1]),
        Err(Error::Limit)
    ));
    let (body, digest) = bytes.split_last_chunk::<{ blake3::OUT_LEN }>().unwrap();
    let mut corrupted = bytes.clone();
    corrupted[body.len() - 1] ^= 1;
    assert_ne!(
        &blake3::hash(&corrupted[..body.len()]).as_bytes()[..],
        digest
    );
    assert!(matches!(
        Shader3dAsset::from_cooked(&corrupted),
        Err(Error::Digest)
    ));

    for abi in [0u32, 1, 3] {
        let mut invalid = body.to_vec();
        invalid[8..12].copy_from_slice(&abi.to_le_bytes());
        sign(&mut invalid);
        assert!(matches!(
            Shader3dAsset::from_cooked(&invalid),
            Err(Error::HookAbi(version)) if version == abi
        ));
    }
    for (offset, replacement) in [
        (4, &[2, 0, 0, 0][..]),
        (TIER_OFFSET, &[MaterialLayoutTier::LeanPbr as u8]),
        (FLAGS_OFFSET, &[VERTEX]),
        (FLAGS_OFFSET, &[super::LIGHTING | SCENE_COLOR]),
        (FLAGS_OFFSET, &[128]),
        (PADDING_OFFSET, &f32::NAN.to_le_bytes()),
        (SOURCE_LENGTH_OFFSET, &u32::MAX.to_le_bytes()),
        (AUTHORED_OFFSET, &u32::MAX.to_le_bytes()),
        (PARAMETER_COUNT_OFFSET, &[255]),
        (PARAMETER_COUNT_OFFSET + 1, &[255]),
    ] {
        let mut invalid = body.to_vec();
        invalid[offset..offset + replacement.len()].copy_from_slice(replacement);
        sign(&mut invalid);
        assert!(
            Shader3dAsset::from_cooked(&invalid).is_err(),
            "offset {offset}"
        );
    }

    let mut altered_base = body.to_vec();
    let source_start = PARAMETER_COUNT_OFFSET + 3;
    altered_base[source_start] ^= 1;
    sign(&mut altered_base);
    assert!(matches!(
        Shader3dAsset::from_cooked(&altered_base),
        Err(Error::Metadata)
    ));
}

fn replace_authored(shader: &Shader3dAsset, authored: &str) -> Vec<u8> {
    let mut bytes = shader.encode_cooked().unwrap();
    let compiled = shader.compiled();
    bytes.truncate(
        bytes.len() - blake3::OUT_LEN - (compiled.source().len() - compiled.authored_offset),
    );
    bytes.extend_from_slice(authored.as_bytes());
    let source_len = (compiled.authored_offset - compiled.options.shader_base(compiled.hooks).len()
        + authored.len()) as u32;
    bytes[SOURCE_LENGTH_OFFSET..SOURCE_LENGTH_OFFSET + 4]
        .copy_from_slice(&source_len.to_le_bytes());
    sign(&mut bytes);
    bytes
}

#[test]
fn revalidates_uniformity_and_the_tier_budget_after_digest_verification() {
    let shader = material(LIGHTING);
    let divergent = LIGHTING.replace(
        "return input.shaded_color;",
        "if input.uv0.x > 0.5 { return vec3f(dpdx(input.uv0.x)); }\nreturn input.shaded_color;",
    );
    let bytes = replace_authored(&shader, &divergent);
    assert!(matches!(
        Shader3dAsset::from_cooked(&bytes),
        Err(Shader3dAssetError::Shader(ShaderCompileError::Invalid(message)))
            if message.contains("dpdx")
    ));

    let over_budget = format!(
        "@group(3) @binding(4) var extra_a: texture_2d<f32>;\n\
         @group(3) @binding(5) var extra_b: texture_2d<f32>;\n\
         @group(3) @binding(6) var extra_c: texture_2d<f32>;\n{LIGHTING}"
    );
    let bytes = replace_authored(&shader, &over_budget);
    assert!(matches!(
        Shader3dAsset::from_cooked(&bytes),
        Err(Shader3dAssetError::Shader(
            ShaderCompileError::BindingBudget { .. }
        ))
    ));
}

#[cfg(feature = "shader-wesl")]
#[test]
fn material_shader_wesl_fixture_matches_cook() {
    let shader = super::super::compile_material_3d_wesl(
        super::super::WeslSource::new("tint.3d.wesl", include_str!("../../fixtures/tint.3d.wesl")),
        None,
        Material3dOptions::default(),
        |_, _| unreachable!(),
    )
    .unwrap();
    let bytes = Shader3dAsset::from_compiled(shader)
        .encode_cooked()
        .unwrap();
    assert_eq!(bytes, include_bytes!("../../fixtures/tint.nm3s"));
}

#[test]
fn restores_view_and_motion_bindings_for_vertex_displacement() {
    let shader = material(
        r#"
        struct Motion { amplitude: f32, }
        @group(3) @binding(0) var<uniform> motion: Motion;
        @group(3) @binding(4) var custom_sampler: sampler;
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let wind = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).x;
            return VertexDisplacement(vec3f(motion.amplitude * wind), input.world_normal, input.world_tangent);
        }
    "#,
    );
    let bytes = shader.encode_cooked().unwrap();
    let decoded = Shader3dAsset::from_cooked(&bytes).unwrap();
    let compiled = decoded.compiled();
    assert!(compiled.view_resources().wind_field);
    assert!(compiled.hooks().vertex_displace);
    assert_eq!(compiled.previous_parameters_binding(), Some(5));
    assert_eq!(
        compiled.gpu_source(true),
        shader.compiled().gpu_source(true)
    );
}

#[test]
fn padding_signed_zero_has_one_pipeline_and_wire_identity() {
    let compile = |vertex_bounds_padding| {
        Shader3dAsset::from_compiled(
            compile_material_3d(
                LIGHTING,
                None,
                Material3dOptions {
                    vertex_bounds_padding,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    };
    let positive = compile(0.0);
    let negative = compile(-0.0);
    assert_eq!(positive.compiled().digest(), negative.compiled().digest());
    assert_eq!(
        positive.encode_cooked().unwrap(),
        negative.encode_cooked().unwrap()
    );
}

#[test]
fn receiver_is_independent_of_coverage_and_replays_without_killing_opaque_or_blend() {
    let hook = "fn shadow_receiver_offset(input: ShadowReceiverInput) -> vec3f { return input.light_direction * 0.01; }";
    for tier in [MaterialLayoutTier::FullPbr, MaterialLayoutTier::LeanPbr] {
        let options = Material3dOptions {
            tier,
            ..Default::default()
        };
        let shader = compile_material_3d(hook, None, options).unwrap();
        assert!(shader.hooks().shadow_receiver_offset);
        assert!(!shader.hooks().shadow_coverage);
        let bytes = Shader3dAsset::from_compiled(shader)
            .encode_cooked()
            .unwrap();
        let decoded = Shader3dAsset::from_cooked(&bytes).unwrap();
        for cloud in [false, true] {
            let source = decoded.compiled().gpu_source(cloud);
            let module = naga::front::wgsl::parse_str(&source).unwrap();
            let info = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap();
            for entry in ["fs_opaque", "fs_blend"] {
                let i = module
                    .entry_points
                    .iter()
                    .position(|e| e.name == entry)
                    .unwrap();
                assert!(!info.get_entry_point(i).may_kill);
            }
        }
    }
    assert!(
        compile_material_3d(
            hook,
            None,
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(compile_material_3d(&hook.replace("vec3f", "f32"), None, Default::default()).is_err());
}
