use super::*;

#[test]
fn imports_engine_and_project_modules_with_conditional_translation() {
    let source = r"
import nara::core::math::unit;
import super::tint::gain;

@if(BRIGHT) const INTENSITY: f32 = 2.0;
@else const INTENSITY: f32 = 1.0;

@fragment
fn shades() -> @location(0) vec4f {
    return vec4f(unit(vec3f(1.0), vec3f(0.0)) * gain() * INTENSITY, 1.0);
}
";
    let compile = |bright| {
        let settings = [("BRIGHT", bright)];
        let mut paths = Vec::new();
        let wgsl = compile_wesl(
            WeslSource::new("materials/light.wesl", source).with_features(&settings),
            |path, limit| {
                paths.push(path.to_owned());
                assert!(limit > source.len());
                Ok("fn gain() -> f32 { return 0.5; }".to_owned())
            },
        )
        .unwrap();
        assert_eq!(paths, ["materials/tint.wesl"]);
        assert!(wgsl.contains("fn shades()"));
        assert!(!wgsl.contains("@if"));
        assert!(!wgsl.contains("import "));
        wgsl
    };
    let dim = compile(false);
    let bright = compile(true);
    assert!(dim.contains("const INTENSITY: f32 = 1.0;"));
    assert!(bright.contains("const INTENSITY: f32 = 2.0;"));
    assert_eq!(compile(true), bright);
}

#[test]
fn originating_module_and_line_are_reported_for_syntax_and_type_errors() {
    let entry = WeslSource::new(
        "fx/main.wesl",
        "import super::color::shade;\n@fragment fn main() -> @location(0) vec4f { return shade(); }",
    );
    let compile = |companion: &str| {
        compile_wesl(entry, |path, _| {
            assert_eq!(path, "fx/color.wesl");
            Ok(companion.to_owned())
        })
        .unwrap_err()
        .to_string()
    };
    let syntax = compile("\n\nfn shade() -> vec4f { let = 1.0; return vec4f(1.0); }");
    assert!(syntax.contains("fx/color.wesl:3:"), "{syntax}");
    let typed = compile("\n\nfn shade() -> vec4f { return 1.0; }");
    assert!(typed.contains("fx/color.wesl:3:"), "{typed}");
    assert!(typed.contains("return"), "{typed}");
}

#[test]
fn complete_shaders_require_explicit_imports_and_an_entry_point() {
    let entry = WeslSource::new(
        "fx/main.post.wesl",
        "import super::color::shade;\nconst gain = 0.5;\n@fragment fn main() -> @location(0) vec4f { return shade(); }",
    );
    let error = compile_wesl(entry, |_, _| {
        Ok("fn shade() -> vec4f { return vec4f(gain); }".to_owned())
    })
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("gain") && error.contains("fx/color.wesl"),
        "{error}"
    );

    let library = "fn gain() -> f32 { return 1.0; }";
    let entry = WeslSource::new("fx/main.post.wesl", library);
    assert!(matches!(
        compile_wesl(entry, |_, _| unreachable!()),
        Err(WeslError::MissingEntryPoint)
    ));
    assert!(matches!(
        validate_shader_wgsl(library),
        Err(WeslError::MissingEntryPoint)
    ));
}

#[test]
fn a_conditional_error_keeps_the_imported_module_snapshot() {
    let entry = WeslSource::new(
        "fx/main.wesl",
        "import super::color::shade;\n@fragment fn main() -> @location(0) vec4f { return shade(); }",
    );
    let mut reads = 0;
    let error = compile_wesl(entry, |_, _| {
        reads += 1;
        assert_eq!(reads, 1);
        Ok("@else fn shade() -> vec4f { return vec4f(1.0); }".to_owned())
    })
    .unwrap_err()
    .to_string();
    assert_eq!(reads, 1);
    assert!(error.contains("fx/color.wesl:1:"), "{error}");
}
