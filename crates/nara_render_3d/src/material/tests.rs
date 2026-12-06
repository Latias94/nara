use nara_render_core::material::shader::{parse_wgsl, validate_wgsl};

use super::*;

#[cfg(feature = "shader-wesl")]
mod wesl;

const PLAIN: &str = r#"
fn material_color(input: MaterialInput) -> vec3f {
    return input.shaded_color * input.roughness;
}
"#;

const TYPED: &str = r#"
fn material_color(input: MaterialInput) -> vec3f {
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

fn parameters(strength: f32) -> Tint {
    Tint {
        strength,
        tint: Vec3::new(0.25, -0.0, 2.0),
        channel: 7,
    }
}

#[test]
fn parameterless_extensions_keep_the_stock_interface() {
    let mut material = Material3d::from_wgsl(PLAIN).unwrap();
    assert!(material.uniform_data().is_none());
    assert!(material.parameter_values().is_none());
    assert!(matches!(
        material.set_parameters(&parameters(1.0)),
        Err(Material3dShaderError::MissingParameters)
    ));
    let unresolved = "fn material_color(input: MaterialInput) -> vec3f { return input.unknown; }";
    assert!(matches!(
        Material3d::from_wgsl(unresolved),
        Err(Material3dShaderError::Invalid(_))
    ));
    assert!(matches!(
        Material3d::from_wgsl(&" ".repeat(64 * 1024 + 1)),
        Err(Material3dShaderError::TooLarge)
    ));
    let hook = format!("fn fullscreen_position() -> vec2f {{ return vec2f(0.0); }}\n{PLAIN}");
    Material3d::from_wgsl(&hook).unwrap();
}

#[test]
fn typed_uniform_matches_encase_and_is_only_used_by_mesh_color() {
    let tint = parameters(1.5);
    let material = Material3d::from_parameters(TYPED, &tint).unwrap();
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

    let module = parse_wgsl(material.source()).unwrap();
    let info = validate_wgsl(&module, material.source()).unwrap();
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
            matches!(entry.name.as_str(), "fs_mask" | "fs_shadow_mask")
                || entry.name.ends_with("_lod"),
            "{}",
            entry.name,
        );
    }
}

#[test]
fn value_updates_preserve_pipeline_identity_and_old_draw_snapshots() {
    let mut material = Material3d::from_parameters(TYPED, &parameters(0.0)).unwrap();
    let old = material.clone();
    let independent = Material3d::from_parameters(TYPED, &parameters(0.0)).unwrap();
    assert_eq!(old.uniform_data(), independent.uniform_data());
    assert_eq!(old.digest(), independent.digest());
    let plain = Material3d::from_wgsl(PLAIN).unwrap();
    let typed = Material3d::from_parameters(PLAIN, &parameters(0.0)).unwrap();
    let different_layout =
        Material3d::from_parameters(PLAIN, &DifferentLayout { strength: 0.0 }).unwrap();
    assert_ne!(plain.digest(), typed.digest());
    assert_ne!(typed.digest(), different_layout.digest());

    material.set_parameters(&parameters(-0.0)).unwrap();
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
    let mut material = Material3d::from_parameters(TYPED, &parameters(1.0)).unwrap();
    let before = material.uniform_data().unwrap().clone();
    assert!(matches!(
        material.set_parameters(&DifferentLayout { strength: 1.0 }),
        Err(Material3dShaderError::ParameterLayout)
    ));
    assert!(matches!(
        material.read_parameters::<DifferentLayout>(),
        Err(Material3dShaderError::ParameterLayout)
    ));
    assert!(matches!(
        material.set_parameters(&parameters(f32::NAN)),
        Err(Material3dShaderError::Parameters(
            MaterialDeclarationError::NonFiniteParameter(_)
        ))
    ));
    assert!(matches!(
        material.set_parameter_values(MaterialParameterValues::new()),
        Err(Material3dShaderError::Parameters(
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
        shader::compile(TYPED, Some(&wrong)),
        Err(Material3dShaderError::Invalid(message)) if message.contains("span")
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
            matches!(
                Material3d::from_wgsl(&format!("{PLAIN}\n{extra}")),
                Err(Material3dShaderError::Interface)
            ),
            "{extra}"
        );
        assert!(
            matches!(
                Material3d::from_parameters(&format!("{TYPED}\n{extra}"), &parameters(1.0)),
                Err(Material3dShaderError::Interface)
            ),
            "{extra}"
        );
    }
    for unavailable in [
        "shadow_camera[0].xyz",
        "joints[0][0].xyz",
        "vec3f(f32(instance_draws[0]))",
        "vec3f(f32(morph_words[0]))",
    ] {
        let hook =
            format!("fn material_color(input: MaterialInput) -> vec3f {{ return {unavailable}; }}");
        assert!(matches!(
            Material3d::from_wgsl(&hook),
            Err(Material3dShaderError::Interface)
        ));
    }
}

#[test]
fn rejects_discard_in_the_color_hook_or_its_helpers() {
    for hook in [
        r#"
fn material_color(input: MaterialInput) -> vec3f {
    if input.roughness < 0.2 { discard; }
    return input.shaded_color;
}
"#,
        r#"
fn apply_cutoff(roughness: f32) {
    if roughness < 0.2 { discard; }
}
fn color(input: MaterialInput) -> vec3f {
    apply_cutoff(input.roughness);
    return input.shaded_color;
}
fn material_color(input: MaterialInput) -> vec3f { return color(input); }
"#,
    ] {
        assert!(matches!(
            Material3d::from_wgsl(hook),
            Err(Material3dShaderError::FragmentDiscard)
        ));
    }
}
