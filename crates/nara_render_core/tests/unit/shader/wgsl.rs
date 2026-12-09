
use super::*;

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
