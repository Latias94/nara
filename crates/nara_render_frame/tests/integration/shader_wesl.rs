use nara_render_frame::shader::*;

#[test]
fn region_abi_lowers_and_matches_two_u32_vectors() {
    let source = r"
import nara::core::region::{ImageRegionUniform, region_uv_from_display_uv, region_is_in_bounds, region_clamp_uv, region_clamp_texel};
@group(0) @binding(0) var<uniform> region: ImageRegionUniform;
@fragment fn test_region() -> @location(0) vec4f {
    let uv = region_uv_from_display_uv(region, vec2f(0.5), vec2f(0.0));
    if !region_is_in_bounds(region, uv) { discard; }
    return vec4f(region_clamp_uv(region, uv), vec2f(region_clamp_texel(region, vec2i(-1))));
}";
    let wgsl = compile_wesl(
        WeslSource::new("region.wesl", source),
        |_, _| unreachable!(),
    )
    .unwrap();
    let module = naga::front::wgsl::parse_str(&wgsl).unwrap();
    let ty = module.global_variables.iter().next().unwrap().1.ty;
    let naga::TypeInner::Struct { members, span } = &module.types[ty].inner else {
        panic!()
    };
    assert_eq!(*span, 32);
    assert_eq!(members.len(), 2);
    for (member, (name, offset)) in members.iter().zip([("active_rect", 0), ("allocation", 16)]) {
        assert_eq!(member.name.as_deref(), Some(name));
        assert_eq!(member.offset, offset);
        assert!(matches!(
            module.types[member.ty].inner,
            naga::TypeInner::Vector {
                size: naga::VectorSize::Quad,
                scalar: naga::Scalar::U32
            }
        ));
    }
}

#[test]
fn imports_engine_and_project_modules_with_conditional_translation() {
    let source = r"
// @publish import in a comment is ordinary text.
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
fn each_public_helper_lowers_to_a_shader_without_extra_bindings_or_entry_points() {
    for (helper, color) in [
        ("core::color::aces_fitted", "aces_fitted(vec3f(1.0))"),
        ("core::math::unit", "unit(vec3f(1.0), vec3f(0.0))"),
        (
            "post::fullscreen::fullscreen_position",
            "vec3f(fullscreen_position(0u), 0.0)",
        ),
    ] {
        let source = format!(
            "import nara::{helper};\n@fragment fn main() -> @location(0) vec4f {{ return vec4f({color}, 1.0); }}"
        );
        let wgsl = compile_wesl(WeslSource::new("fx/main.wesl", &source), |_, _| {
            panic!("public engine helpers should resolve without project reads")
        })
        .unwrap_or_else(|error| panic!("{helper}: {error}"));
        let module = naga::front::wgsl::parse_str(&wgsl).unwrap();
        let [entry] = module.entry_points.as_slice() else {
            panic!("{helper} must preserve only the project entry point");
        };
        assert_eq!(entry.name, "main");
        assert!(
            module
                .global_variables
                .iter()
                .all(|(_, var)| var.binding.is_none())
        );
    }
}

#[test]
fn internal_stock_modules_are_unavailable_to_project_shaders() {
    for (import, body) in [
        (
            "nara::render2d::tile_vertex::tile_projection",
            "return vec4f(tile_projection()[0], 0.0, 1.0);",
        ),
        (
            "nara::render2d::vertex_output::VertexOutput",
            "var vertex: VertexOutput; return vertex.color;",
        ),
    ] {
        let source =
            format!("import {import};\n@fragment fn main() -> @location(0) vec4f {{ {body} }}");
        let error = compile_wesl(WeslSource::new("fx/main.wesl", &source), |_, _| {
            panic!("internal engine modules should not fall through to project reads")
        })
        .unwrap_err();
        let WeslError::Lowering { path, message } = error else {
            panic!("{import}: expected a lowering error, got {error:?}");
        };
        let (module, _) = import.rsplit_once("::").unwrap();
        assert_eq!(path, "fx/main.wesl");
        assert!(message.contains(module), "{message}");
        assert!(
            message.contains("not a public Nara shader helper"),
            "{message}"
        );
    }
}

#[test]
fn rejects_published_imports_in_the_entry_before_conditional_translation() {
    let source = "\n@if(DISABLED) @ /* split attribute */ publish\nimport nara::core::math::unit;\nfn shade() {}";
    let error = lower_wesl(
        WeslSource::new("fx/hook.wesl", source),
        |_, _| unreachable!(),
    )
    .map(|_| ())
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("`@publish import` is not supported"),
        "{error}"
    );
    assert!(error.contains("fx/hook.wesl:2:"), "{error}");
}

#[test]
fn rejects_published_imports_in_project_dependencies() {
    let entry = WeslSource::new(
        "fx/main.wesl",
        "import super::color::shade;\n@fragment fn main() -> @location(0) vec4f { return vec4f(shade(vec3f(1.0), vec3f(0.0)), 1.0); }",
    );
    let error = compile_wesl(entry, |path, _| {
        assert_eq!(path, "fx/color.wesl");
        Ok("\n\n@publish import nara::core::math::unit as shade;".into())
    })
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("`@publish import` is not supported"),
        "{error}"
    );
    assert!(error.contains("fx/color.wesl:3:"), "{error}");
}

#[test]
fn mutually_published_project_modules_fail_before_following_the_reexport() {
    for (module, first_read) in [("a", "fx/a.wesl"), ("b", "fx/b.wesl")] {
        let source = format!(
            "import super::{module}::shade;\n@fragment fn main() -> @location(0) vec4f {{ return shade(); }}"
        );
        let mut reads = Vec::new();
        let error = compile_wesl(WeslSource::new("fx/main.wesl", &source), |path, _| {
            reads.push(path.to_owned());
            let source = match path {
                "fx/a.wesl" => "@publish import super::b::shade;",
                "fx/b.wesl" => "@publish import super::a::shade;",
                _ => panic!("unexpected project module {path}"),
            };
            Ok(source.to_owned())
        })
        .unwrap_err();
        let WeslError::Lowering { path, message } = error else {
            panic!("{first_read}: expected a lowering error, got {error:?}");
        };
        assert_eq!(path, "fx/main.wesl");
        assert_eq!(reads, [first_read]);
        assert!(
            message.contains("`@publish import` is not supported"),
            "{message}"
        );
        assert!(message.contains(&format!("{first_read}:1:")), "{message}");
    }
}

#[test]
fn project_imports_remain_local_under_wesl_visibility_rules() {
    let entry = WeslSource::new(
        "fx/main.wesl",
        "import super::bridge::shade;\n@fragment fn main() -> @location(0) vec4f { return shade(); }",
    );
    for (import, diagnostic) in [
        ("import", "visibility"),
        ("public import", "`public import` is not supported"),
    ] {
        let error = compile_wesl(entry, |path, _| {
            assert_eq!(path, "fx/bridge.wesl");
            Ok(format!("{import} super::main::shade;"))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains(diagnostic), "{error}");
        assert!(error.contains("bridge"), "{error}");
    }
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

#[test]
fn lower_wesl_reports_duplicate_declarations_without_panicking() {
    let source = "import nara::core::math::PI;\nfn helper() -> f32 { return 1.0; }\nfn helper() -> f32 { return PI; }\n";
    let error = lower_wesl(
        WeslSource::new("fx/dup.wesl", source),
        |_, _| unreachable!(),
    )
    .err()
    .expect("duplicate declaration must fail")
    .to_string();
    assert!(
        error.contains("helper") && error.contains("fx/dup.wesl:3:"),
        "{error}"
    );
}
