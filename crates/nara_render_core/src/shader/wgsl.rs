use std::{error::Error, fmt::Write as _};

use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};

use super::uniformity;

/// Maximum UTF-8 byte length of a shader compiler diagnostic.
pub const MAX_DIAGNOSTIC_BYTES: usize = 8_192;
const MAX_ANNOTATED_SOURCE_BYTES: usize = 65_536;
const MAX_DIAGNOSTIC_SPANS: usize = 16;

/// Parses complete WGSL source and bounds the compiler diagnostic.
pub fn parse_wgsl(source: &str) -> Result<naga::Module, String> {
    parse(source, |_| None)
}

pub(crate) fn parse(
    source: &str,
    origin: impl Fn(usize) -> Option<String>,
) -> Result<naga::Module, String> {
    naga::front::wgsl::parse_str(source).map_err(|error| {
        let message = if source.len() <= MAX_ANNOTATED_SOURCE_BYTES
            && error.labels().len() <= MAX_DIAGNOSTIC_SPANS
            && error.notes().len() <= MAX_DIAGNOSTIC_SPANS
        {
            error.emit_to_string(source)
        } else {
            let location = error
                .labels()
                .find_map(|(span, _)| span.is_defined().then(|| span.location(source)));
            compiler_summary(&error, location)
        };
        let mapped = error
            .labels()
            .take(MAX_DIAGNOSTIC_SPANS)
            .find_map(|(span, _)| origin(span.to_range()?.start));
        diagnostic_at(message, mapped)
    })
}

/// Validates a parsed module with Naga's baseline WebGPU capabilities and fragment uniformity.
pub fn validate_wgsl(module: &naga::Module, source: &str) -> Result<ModuleInfo, String> {
    validate(module, source, |_| None)
}

pub(crate) fn validate(
    module: &naga::Module,
    source: &str,
    origin: impl Fn(usize) -> Option<String>,
) -> Result<ModuleInfo, String> {
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::SHADER_FLOAT16_IN_FLOAT32,
    )
    .validate(module)
    .map_err(|error| {
        let location = error.location(source);
        let message = if source.len() <= MAX_ANNOTATED_SOURCE_BYTES
            && error.spans().len() <= MAX_DIAGNOSTIC_SPANS
        {
            error.emit_to_string(source)
        } else {
            compiler_summary(&error, location)
        };
        let mapped = error
            .spans()
            .take(MAX_DIAGNOSTIC_SPANS)
            .find_map(|(span, _)| origin(span.to_range()?.start));
        diagnostic_at(message, mapped)
    })?;
    uniformity::validate(module, &info).map_err(|error| {
        let span = error.span();
        let offset = span
            .to_range()
            .map(|range| range.start)
            .filter(|&offset| source.is_char_boundary(offset));
        let location = offset.map(|_| span.location(source));
        diagnostic_at(compiler_summary(&error, location), offset.and_then(origin))
    })?;
    Ok(info)
}

fn diagnostic_at(message: String, origin: Option<String>) -> String {
    let diagnostic = match origin {
        Some(origin) => format!("WESL source at {origin}\n{message}"),
        None => message,
    };
    bounded_diagnostic(diagnostic)
}

fn compiler_summary(error: &dyn Error, location: Option<naga::SourceLocation>) -> String {
    let mut summary = bounded_diagnostic(error.to_string());
    if let Some(location) = location {
        let _ = write!(
            summary,
            "\nWGSL line {}, column {}",
            location.line_number, location.line_position
        );
    }
    let mut cause = error.source();
    for _ in 0..MAX_DIAGNOSTIC_SPANS {
        let Some(current) = cause else {
            break;
        };
        if summary.len() >= MAX_DIAGNOSTIC_BYTES {
            break;
        }
        summary.push_str("\ncaused by: ");
        summary.push_str(&bounded_diagnostic(current.to_string()));
        cause = current.source();
    }
    bounded_diagnostic(summary)
}

pub(super) fn bounded_diagnostic(mut diagnostic: String) -> String {
    const TRUNCATED: &str = "\n[diagnostic truncated]";
    if diagnostic.len() > MAX_DIAGNOSTIC_BYTES {
        let mut end = MAX_DIAGNOSTIC_BYTES - TRUNCATED.len();
        while !diagnostic.is_char_boundary(end) {
            end -= 1;
        }
        diagnostic.truncate(end);
        diagnostic.push_str(TRUNCATED);
    }
    diagnostic
}

#[cfg(test)]
mod tests {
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
}
