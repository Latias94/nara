use nara_render_core::material::shader::{parse_wgsl, validate_wgsl};

use nara_asset::image::{ImageAsset, SamplerDescriptor};
use nara_pbr_shader::compile_material_3d;
use nara_render_3d::material::*;
use std::sync::Arc;

#[cfg(feature = "shader-wesl")]
mod wesl;

const PLAIN: &str = r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * input.roughness;
}
"#;

const TYPED: &str = r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let gain = material_parameters.strength + f32(material_parameters.channel);
    let n = input.world_normal;
    let specular: EnvironmentSpecular = ibl_specular(n, n, 0.5, vec3f(0.04));
    let lighting = ibl_sky(n) + ibl_diffuse(n) + specular.radiance * specular.reflectance;
    return (input.shaded_color + lighting) * material_parameters.tint * gain;
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, MaterialParameters)]
struct Tint {
    #[material(id = "surface.gain")]
    strength: f32,
    #[material(id = "surface.color")]
    tint: Vec3,
    #[material(id = "surface.channel")]
    channel: u32,
}

#[derive(MaterialParameters)]
struct DifferentLayout {
    #[material(id = "surface.gain")]
    strength: f32,
}

#[derive(MaterialParameters)]
struct DifferentIds {
    #[material(id = "surface.strength")]
    strength: f32,
    #[material(id = "surface.color")]
    tint: Vec3,
    #[material(id = "surface.channel")]
    channel: u32,
}

#[derive(MaterialParameters)]
struct DifferentKind {
    #[material(id = "surface.gain")]
    strength: f32,
    #[material(id = "surface.color")]
    tint: Vec3,
    #[material(id = "surface.channel")]
    channel: f32,
}

fn parameters(strength: f32) -> Tint {
    Tint {
        strength,
        tint: Vec3::new(0.25, -0.0, 2.0),
        channel: 7,
    }
}

#[test]
fn parameterless_extensions_keep_the_stock_interface() {
    let mut material = ShaderMaterial3d::from_wgsl(PLAIN).unwrap();
    assert!(material.uniform_data().is_none());
    assert!(material.parameter_values().is_none());
    assert!(matches!(
        material.set_parameters(&parameters(1.0)),
        Err(MaterialBindingError::MissingParameters)
    ));
    let unresolved =
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.unknown; }";
    assert!(matches!(
        ShaderMaterial3d::from_wgsl(unresolved),
        Err(ShaderCompileError::Invalid(_))
    ));
    assert!(matches!(
        ShaderMaterial3d::from_wgsl(&" ".repeat(64 * 1024 + 1)),
        Err(ShaderCompileError::TooLarge)
    ));
    let hook = format!("fn fullscreen_position() -> vec2f {{ return vec2f(0.0); }}\n{PLAIN}");
    ShaderMaterial3d::from_wgsl(&hook).unwrap();
}

#[test]
fn cooked_material_instantiates_typed_and_reflected_parameter_values() {
    let tint = parameters(1.5);
    let compiled = compile_material_3d(
        TYPED,
        Some(&Tint::parameter_layout().unwrap()),
        Material3dOptions::default(),
    )
    .unwrap();
    let cooked = Shader3dAsset::from_compiled(compiled)
        .encode_cooked()
        .unwrap();
    let shader = Shader3dAsset::from_cooked(&cooked).unwrap();
    let typed = ShaderMaterial3d::from_cooked_parameters(&shader, &tint).unwrap();
    let reflected =
        ShaderMaterial3d::from_cooked_with_values(&shader, tint.parameter_values().unwrap())
            .unwrap();
    assert_eq!(typed.digest(), shader.compiled().digest());
    assert_eq!(typed.read_parameters::<Tint>().unwrap(), tint);
    assert_eq!(typed.uniform_data(), reflected.uniform_data());
    assert!(matches!(
        ShaderMaterial3d::from_cooked_parameters(&shader, &DifferentLayout { strength: 1.0 }),
        Err(MaterialBindingError::ParameterLayout)
    ));

    let different_ids = DifferentIds {
        strength: tint.strength,
        tint: tint.tint,
        channel: tint.channel,
    };
    assert!(matches!(
        ShaderMaterial3d::from_cooked_parameters(&shader, &different_ids),
        Err(MaterialBindingError::ParameterLayout)
    ));
    let source = format!(
        "struct MaterialParameters {{ strength: f32, tint: vec3f, channel: u32 }};\n\
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;\n{TYPED}"
    );
    let authored = Shader3dAsset::from_compiled(
        compile_material_3d(&source, None, Material3dOptions::default()).unwrap(),
    );
    let authored = Shader3dAsset::from_cooked(&authored.encode_cooked().unwrap()).unwrap();
    let typed = ShaderMaterial3d::from_cooked_parameters(&authored, &tint).unwrap();
    let rebound = ShaderMaterial3d::from_cooked_parameters(&authored, &different_ids).unwrap();
    assert_eq!(typed.uniform_data(), rebound.uniform_data());
    let values = MaterialParameterValues::from([
        ("field.0".into(), MaterialParameterValue::F32(tint.strength)),
        (
            "field.1".into(),
            MaterialParameterValue::Vec3(tint.tint.to_array()),
        ),
        ("field.2".into(), MaterialParameterValue::U32(tint.channel)),
    ]);
    let reflected = ShaderMaterial3d::from_cooked_with_values(&authored, values).unwrap();
    assert_eq!(typed.read_parameters::<Tint>().unwrap(), tint);
    assert_eq!(typed.uniform_data(), reflected.uniform_data());
}

#[test]
fn cooked_material_accepts_raw_matrix_bytes_without_a_typed_layout() {
    let source = "
        struct MaterialParameters { matrix: mat4x4f }
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return (material_parameters.matrix * vec4f(input.shaded_color, 1.0)).xyz;
        }
    ";
    let original = compile_material_3d(source, None, Material3dOptions::default()).unwrap();
    let bytes = Shader3dAsset::from_compiled(original)
        .encode_cooked()
        .unwrap();
    let shader = Shader3dAsset::from_cooked(&bytes).unwrap();
    let mut material = ShaderMaterial3d::from_cooked(&shader);
    assert_eq!(material.digest(), shader.compiled().digest());
    let matrix = nara_core::Mat4::IDENTITY.to_cols_array();
    material.set_uniform(&matrix).unwrap();
    let initial = material.material_gen();
    material
        .set_uniform_bytes(bytemuck::bytes_of(&matrix))
        .unwrap();
    assert_eq!(material.material_gen(), initial);
    material.validate_resources().unwrap();
    assert!(matches!(
        ShaderMaterial3d::from_cooked_with_values(&shader, MaterialParameterValues::default()),
        Err(MaterialBindingError::MissingParameters)
    ));
}

#[test]
fn transfers_reject_equal_bytes_from_a_different_typed_layout() {
    let tint = parameters(1.5);
    let target = ShaderMaterial3d::from_parameters(TYPED, &tint).unwrap();
    let source = ShaderMaterial3d::from_parameters(
        TYPED,
        &DifferentKind {
            strength: tint.strength,
            tint: tint.tint,
            channel: f32::from_bits(tint.channel),
        },
    )
    .unwrap();
    assert_eq!(target.uniform_data(), source.uniform_data());
    assert!(matches!(
        target.with_resources_from(&source),
        Err(MaterialBindingError::ParameterLayout)
    ));

    let compatible = ShaderMaterial3d::from_parameters(TYPED, &parameters(2.5)).unwrap();
    let transferred = target.with_resources_from(&compatible).unwrap();
    assert!(std::ptr::eq(transferred.shader(), target.shader()));
    assert_eq!(transferred.uniform_data(), compatible.uniform_data());
}

#[test]
fn transfers_check_raw_uniform_size_against_the_target_shader() {
    let wgsl = |ty: &str, access: &str| {
        format!(
            "struct MaterialParameters {{ tint: {ty} }}
            @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
            fn lighting_custom(input: LightingCustomInput) -> vec3f {{
                return input.shaded_color * {access};
            }}"
        )
    };
    let target =
        ShaderMaterial3d::from_wgsl(&wgsl("mat4x4f", "material_parameters.tint[0].xyz")).unwrap();
    let mut source =
        ShaderMaterial3d::from_wgsl(&wgsl("vec4f", "material_parameters.tint.xyz")).unwrap();
    source.set_uniform(&[1.0_f32; 4]).unwrap();
    assert!(matches!(
        target.with_resources_from(&source),
        Err(MaterialBindingError::UniformSize {
            expected: 64,
            actual: 16
        })
    ));
}

#[test]
fn transfers_reject_incompatible_resource_bindings() {
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};

    let source_wgsl = r#"
@group(3) @binding(4) var detail: texture_2d<f32>;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * f32(textureDimensions(detail).x);
}
"#;
    let target_wgsl = source_wgsl.replace("texture_2d", "texture_2d_array");
    let target = ShaderMaterial3d::from_wgsl(&target_wgsl).unwrap();
    let mut source = ShaderMaterial3d::from_wgsl(source_wgsl).unwrap();
    let pixel = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    source.set_custom_texture(4, pixel).unwrap();
    source.validate_resources().unwrap();
    assert!(matches!(
        target.with_resources_from(&source),
        Err(MaterialBindingError::Kind { binding: 4, .. })
    ));
}

#[test]
fn typed_uniform_matches_encase_and_is_only_used_by_mesh_color() {
    let tint = parameters(1.5);
    let material = ShaderMaterial3d::from_parameters(TYPED, &tint).unwrap();
    let expected: Vec<_> = [
        0x3fc0_0000_u32,
        0,
        0,
        0,
        0x3e80_0000,
        0x8000_0000,
        0x4000_0000,
        7,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    assert_eq!(material.uniform_data().unwrap().as_ref(), expected);
    assert_eq!(tint.encode_uniform().unwrap(), expected);
    assert_eq!(material.read_parameters::<Tint>().unwrap(), tint);

    let module = parse_wgsl(material.shader().source()).unwrap();
    let info = validate_wgsl(&module, material.shader().source()).unwrap();
    let (handle, uniform) = module
        .global_variables
        .iter()
        .find(|(_, global)| global.name.as_deref() == Some("material_parameters"))
        .unwrap();
    assert_eq!(
        uniform.binding,
        Some(naga::ResourceBinding {
            group: 3,
            binding: 0
        })
    );
    for (index, entry) in module.entry_points.iter().enumerate() {
        let entry_info = info.get_entry_point(index);
        assert_eq!(
            !entry_info[handle].is_empty(),
            matches!(
                entry.name.as_str(),
                "fs_opaque"
                    | "fs_mask"
                    | "fs_blend"
                    | "fs_opaque_lod"
                    | "fs_mask_lod"
                    | "fs_blend_lod"
            ),
            "{}",
            entry.name,
        );
        assert_eq!(
            entry_info.may_kill,
            matches!(
                entry.name.as_str(),
                "fs_mask"
                    | "fs_shadow_mask"
                    | "fs_depth_mask"
                    | "fs_outline_mask"
                    | "fs_xray_mask"
                    | "fs_bloom_mask_mask"
            ) || entry.name.ends_with("_lod"),
            "{}",
            entry.name,
        );
    }
}

#[test]
fn value_updates_preserve_pipeline_identity_and_old_draw_snapshots() {
    let mut material = ShaderMaterial3d::from_parameters(TYPED, &parameters(0.0)).unwrap();
    let old = material.clone();
    let independent = ShaderMaterial3d::from_parameters(TYPED, &parameters(0.0)).unwrap();
    assert_eq!(old.uniform_data(), independent.uniform_data());
    assert_eq!(old.digest(), independent.digest());
    let plain = ShaderMaterial3d::from_wgsl(PLAIN).unwrap();
    let typed = ShaderMaterial3d::from_parameters(PLAIN, &parameters(0.0)).unwrap();
    let different_layout =
        ShaderMaterial3d::from_parameters(PLAIN, &DifferentLayout { strength: 0.0 }).unwrap();
    assert_ne!(plain.digest(), typed.digest());
    assert_ne!(typed.digest(), different_layout.digest());

    material.set_parameters(&parameters(-0.0)).unwrap();
    assert!(material.material_gen() > old.material_gen());
    assert_eq!(material.digest(), old.digest());
    assert_ne!(material.uniform_data(), old.uniform_data());
    assert_eq!(old.read_parameters::<Tint>().unwrap().strength.to_bits(), 0);
    assert_eq!(
        material
            .read_parameters::<Tint>()
            .unwrap()
            .strength
            .to_bits(),
        (-0.0f32).to_bits(),
    );

    let mut values = material.parameter_values().unwrap().clone();
    values.insert("surface.channel".into(), MaterialParameterValue::U32(2));
    material.set_parameter_values(values).unwrap();
    assert_eq!(material.read_parameters::<Tint>().unwrap().channel, 2);
    assert_eq!(old.read_parameters::<Tint>().unwrap().channel, 7);
    assert_eq!(material.digest(), old.digest());
}

#[test]
fn failed_value_updates_leave_the_admitted_uniform_intact() {
    let mut material = ShaderMaterial3d::from_parameters(TYPED, &parameters(1.0)).unwrap();
    let before = material.uniform_data().unwrap().clone();
    assert!(matches!(
        material.set_parameters(&DifferentLayout { strength: 1.0 }),
        Err(MaterialBindingError::ParameterLayout)
    ));
    assert!(matches!(
        material.read_parameters::<DifferentLayout>(),
        Err(MaterialBindingError::ParameterLayout)
    ));
    assert!(matches!(
        material.set_parameters(&parameters(f32::NAN)),
        Err(MaterialBindingError::Parameters(
            MaterialDeclarationError::NonFiniteParameter(_)
        ))
    ));
    assert!(matches!(
        material.set_parameter_values(MaterialParameterValues::new()),
        Err(MaterialBindingError::Parameters(
            MaterialDeclarationError::MissingParameter(_)
        ))
    ));
    assert!(Arc::ptr_eq(material.uniform_data().unwrap(), &before));
    assert_eq!(material.read_parameters::<Tint>().unwrap(), parameters(1.0));
}

#[test]
fn rejects_a_layout_inconsistent_with_the_naga_uniform() {
    let layout = Tint::parameter_layout().unwrap();
    let wrong =
        MaterialParameterLayout::new(layout.fields().to_vec(), layout.byte_size() + 16).unwrap();
    assert!(matches!(
        compile_material_3d(TYPED, Some(&wrong), Material3dOptions::default()),
        Err(ShaderCompileError::Invalid(message)) if message.contains("span")
    ));
}

#[test]
fn rejects_undeclared_resources_and_shader_entry_points() {
    for extra in [
        "@group(3) @binding(0) var<uniform> extra: vec4f;",
        "@group(3) @binding(1) var extra: texture_2d<f32>;",
        "@group(1) @binding(1) var<storage, read> extra: array<u32>;",
        "var<workgroup> extra: u32;",
        "override extra: f32 = 1.0;",
        "@fragment fn extra() -> @location(0) vec4f { return vec4f(1.0); }",
        "@fragment fn fs_depth_mask() {}",
    ] {
        assert!(
            ShaderMaterial3d::from_wgsl(&format!("{PLAIN}\n{extra}")).is_err(),
            "{extra}"
        );
        assert!(
            ShaderMaterial3d::from_parameters(&format!("{TYPED}\n{extra}"), &parameters(1.0))
                .is_err(),
            "{extra}"
        );
    }
    for unavailable in [
        "shadow_camera[0].xyz",
        "joints[0][0].xyz",
        "vec3f(f32(instance_draws[0]))",
        "vec3f(f32(morph_words[0]))",
    ] {
        let hook = format!(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f {{ return {unavailable}; }}"
        );
        assert!(ShaderMaterial3d::from_wgsl(&hook).is_err());
    }
}

#[test]
fn rejects_discard_in_the_color_hook_or_its_helpers() {
    for hook in [
        r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    if input.roughness < 0.2 { discard; }
    return input.shaded_color;
}
"#,
        r#"
fn apply_cutoff(roughness: f32) {
    if roughness < 0.2 { discard; }
}
fn color(input: LightingCustomInput) -> vec3f {
    apply_cutoff(input.roughness);
    return input.shaded_color;
}
fn lighting_custom(input: LightingCustomInput) -> vec3f { return color(input); }
"#,
    ] {
        assert!(matches!(
            ShaderMaterial3d::from_wgsl(hook),
            Err(ShaderCompileError::FragmentDiscard { .. })
        ));
    }
}

#[test]
fn reflected_resources_reject_missing_or_mismatched_payloads() {
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};

    let source = r#"
struct MaterialParameters { tint: vec4f }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
@group(3) @binding(4) var layers: texture_2d_array<f32>;
@group(3) @binding(5) var layer_sampler: sampler;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return textureSampleLevel(layers, layer_sampler, input.uv0, 0, 0.0).rgb
        * material_storage[0].rgb * material_parameters.tint.rgb;
}
"#;
    let pixel = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    let other_size = ImageAsset::new(
        ImageExtent::new(1, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![0; 8],
    )
    .unwrap();
    let mut material = ShaderMaterial3d::from_wgsl(source).unwrap();
    let initial_gen = material.material_gen();
    assert!(matches!(
        material.validate_resources(),
        Err(MaterialBindingError::Missing { binding: 0, .. })
    ));
    assert!(matches!(
        material.set_uniform_bytes(vec![0; 12]),
        Err(MaterialBindingError::UniformSize {
            expected: 16,
            actual: 12
        })
    ));
    assert_eq!(material.material_gen(), initial_gen);
    material.set_uniform_bytes(vec![0; 16]).unwrap();
    assert!(matches!(
        material.validate_resources(),
        Err(MaterialBindingError::Missing { binding: 1, .. })
    ));
    assert!(matches!(
        material.set_storage_bytes(vec![0; 12]),
        Err(MaterialBindingError::StorageSize {
            min_size: 16,
            actual: 12
        })
    ));
    material.set_storage_bytes(vec![0; 16]).unwrap();
    assert!(matches!(
        material.set_custom_texture(4, pixel.clone()),
        Err(MaterialBindingError::Kind { binding: 4, .. })
    ));
    assert!(matches!(
        material.set_custom_image_array(4, vec![pixel.clone(), other_size]),
        Err(MaterialBindingError::ArrayLayers { binding: 4 })
    ));
    material.set_custom_image_array(4, vec![pixel]).unwrap();
    material
        .set_custom_sampler(5, SamplerDescriptor::NEAREST_CLAMP)
        .unwrap();
    material.validate_resources().unwrap();
    assert!(material.material_gen() > initial_gen);
}
