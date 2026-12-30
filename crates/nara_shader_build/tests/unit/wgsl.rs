use super::*;

#[test]
fn minification_preserves_token_boundaries_and_line_breaks() {
    for (input, expected) in [
        ("", ""),
        (" \t// /*\r\n /**/ \t", ""),
        (
            " \tvar<uniform>   x:\t f32;  // tail\r\n\t\n  x  ",
            "var<uniform> x: f32;\nx",
        ),
        ("a/**/b/* /* // */ */c// /*", "a b c"),
        ("a/* outer\n/* inner */end*/b", "a\nb"),
        ("a//b\rc//d\u{2028}e", "a\nc\ne"),
        ("a/ /**/ /b -/**/> +/**/= != ->", "a/ /b - > + = != ->"),
        ("x/* 🐋 */β  /* */  Γ", "x β Γ"),
        ("a /* /* */", "a /* /* */"),
    ] {
        let compact = minify_wgsl(input);
        assert_eq!(compact, expected);
        assert_eq!(minify_wgsl(&compact), compact);
    }
}

#[test]
fn minified_shader_validates_with_naga() {
    let source = "@group(0) @binding(0) var<uniform> color: vec4f;
        // entry point
        @fragment fn/**/shade() -> @location(0) vec4f {
            return/* outer /* nested */ */color;
        }";
    for text in [source, &minify_wgsl(source)] {
        validate_wgsl(&parse_wgsl(text).unwrap(), text).unwrap();
    }
}

#[test]
fn derivative_filters_follow_the_operation_site() {
    const HELPER: &str = "fn slope(x: f32) -> f32 { return dpdx(x); }\n";
    const ENTRY: &str = "@fragment fn shade(@location(0) x: f32) -> @location(0) f32 {
            if x > 0.0 { return slope(x); }
            return 0.0;
        }";
    let check = |source: String| validate_wgsl(&parse_wgsl(&source).unwrap(), &source);
    for severity in ["off", "info", "warning"] {
        for prefix in [
            format!("diagnostic({severity}, derivative_uniformity);\n"),
            format!("@diagnostic({severity}, derivative_uniformity) "),
        ] {
            check(format!("{prefix}{HELPER}{ENTRY}")).unwrap();
        }
    }
    for source in [
        format!("{HELPER}@diagnostic(off, derivative_uniformity) {ENTRY}"),
        format!(
            "diagnostic(off, derivative_uniformity);\n@diagnostic(error, derivative_uniformity) {HELPER}{ENTRY}"
        ),
    ] {
        let error = match check(source) {
            Ok(_) => panic!("expected an error at the derivative operation"),
            Err(error) => error,
        };
        assert!(error.contains("dpdx requires uniform"), "{error}");
    }
}

#[test]
fn diagnostic_truncation_preserves_utf8_boundaries() {
    let truncated = bounded_diagnostic("界".repeat(MAX_DIAGNOSTIC_BYTES));
    assert!(truncated.len() <= MAX_DIAGNOSTIC_BYTES);
    assert!(truncated.ends_with("[diagnostic truncated]"));
}

#[test]
fn workgroup_bool_layout_and_entry_selection() {
    for (ty, bytes) in [
        ("array<bool,4096>", 16384),
        ("array<bool,4097>", 16400),
        ("array<Outer,2>", 96),
    ] {
        let source = format!(
            "struct Inner {{ a: bool, b: vec3<bool> }} struct Outer {{ i: Inner, c: bool }} var<workgroup> flags: {ty}; @compute @workgroup_size(1) fn run() {{ _ = flags[0]; }} @fragment fn fs() {{}} "
        );
        let module = parse_wgsl(&source).unwrap();
        let info = validate_wgsl(&module, &source).unwrap();
        let actual = core_workgroup_bytes(&module, &info, 0);
        if bytes > 16384 {
            assert!(actual.unwrap_err().contains("16400"));
        } else {
            assert_eq!(actual.unwrap(), bytes);
        }
        assert!(
            core_workgroup_bytes(&module, &info, 1)
                .unwrap_err()
                .contains("expected a compute")
        );
        assert!(core_workgroup_bytes(&module, &info, module.entry_points.len()).is_err());
    }
}
