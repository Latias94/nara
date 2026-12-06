use nara_render_core::shader::WeslSource;

use super::{CompileError, Material3d, Material3dShaderError, TYPED, Tint, parameters, parse_wgsl};

const ENTRY: &str = "materials/finish.3d.wesl";
const HELPER_PATH: &str = "materials/helper.wesl";
const IMPORTING_HOOK: &str = r#"
import package::materials::helper::{color};
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return color(input.shaded_color);
}
"#;

fn no_project_imports(path: &str, _: usize) -> Result<String, String> {
    panic!("unexpected project import: {path}");
}

#[test]
fn wesl_hook_resolves_builtin_brdf_and_specializes_the_color_path() {
    let hook = WeslSource::new(
        ENTRY,
        r#"
import nara::pbr::brdf::{direct_brdf as imported_brdf};

@if(ADD_DIRECT_LIGHT)
fn contribution(input: LightingCustomInput) -> vec3f {
    let n = input.world_normal;
    return imported_brdf(input.base_color, vec3f(0.04), input.metallic, input.roughness, n, n, n);
}
@else
fn contribution(input: LightingCustomInput) -> vec3f { return input.shaded_color; }

fn lighting_custom(input: LightingCustomInput) -> vec3f { return contribution(input); }
"#,
    );
    let unchanged = Material3d::from_wesl(hook, no_project_imports).unwrap();
    let direct = Material3d::from_wesl(
        hook.with_features(&[("ADD_DIRECT_LIGHT", true)]),
        no_project_imports,
    )
    .unwrap();
    assert_ne!(unchanged.digest(), direct.digest());
    for (material, should_call_brdf) in [(unchanged, false), (direct, true)] {
        assert!(material.uniform_data().is_none());
        let module = parse_wgsl(material.shader().source()).unwrap();
        let (_, contribution) = module
            .functions
            .iter()
            .find(|(_, function)| function.name.as_deref() == Some("contribution"))
            .unwrap();
        assert_eq!(
            contribution
                .body
                .iter()
                .any(|statement| matches!(statement, naga::Statement::Call { .. })),
            should_call_brdf,
        );
    }
}

#[test]
fn wesl_typed_parameters_use_the_existing_uniform_layout() {
    let tint = parameters(1.5);
    let wgsl = Material3d::from_parameters(TYPED, &tint).unwrap();
    let wesl =
        Material3d::from_wesl_parameters(WeslSource::new(ENTRY, TYPED), &tint, no_project_imports)
            .unwrap();
    assert_eq!(wesl.uniform_data(), wgsl.uniform_data());
    assert_eq!(wesl.read_parameters::<Tint>().unwrap(), tint);
}

#[test]
fn wesl_hook_rejects_unused_imported_stages_and_bindings() {
    let root = WeslSource::new(ENTRY, IMPORTING_HOOK);
    for extra in [
        "@fragment fn rogue() -> @location(0) vec4f { return vec4f(1.0); }",
        "@group(3) @binding(1) var rogue: texture_2d<f32>;",
    ] {
        let result = Material3d::from_wesl(root, |path, _| {
            assert_eq!(path, HELPER_PATH);
            Ok(format!(
                "fn color(value: vec3f) -> vec3f {{ return value; }}\n{extra}"
            ))
        });
        assert!(result.is_err(), "{result:?}");
    }
}

#[test]
fn wesl_hook_rejects_discard_in_an_imported_helper() {
    let result = Material3d::from_wesl(WeslSource::new(ENTRY, IMPORTING_HOOK), |path, _| {
        assert_eq!(path, HELPER_PATH);
        Ok(r#"
fn color(value: vec3f) -> vec3f {
    if value.r < 0.5 { discard; }
    return value;
}
"#
        .to_owned())
    });
    assert!(
        matches!(
            result,
            Err(Material3dShaderError::Shader(
                CompileError::FragmentDiscard { .. }
            ))
        ),
        "{result:?}"
    );
}

#[test]
fn wesl_naga_diagnostics_point_to_authored_hook_and_import_declarations() {
    let error = Material3d::from_wesl_parameters(
        WeslSource::new(
            ENTRY,
            "\n\nfn lighting_custom(input: LightingCustomInput) -> vec3f { return input.unknown; }",
        ),
        &parameters(1.0),
        no_project_imports,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains(&format!("{ENTRY}:3:")),
        "{error}"
    );

    let error = Material3d::from_wesl(WeslSource::new(ENTRY, IMPORTING_HOOK), |path, _| {
        assert_eq!(path, HELPER_PATH);
        Ok("\nfn color(value: vec3f) -> vec3f { return value.x; }".to_owned())
    })
    .unwrap_err();
    assert!(
        error.to_string().contains(&format!("{HELPER_PATH}:2:")),
        "{error}"
    );
}
