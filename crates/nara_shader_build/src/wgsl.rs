use std::{error::Error, fmt::Write as _};

use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};

use super::uniformity;

// Naga stores bool as one byte internally. Recompute all enclosing strides and
// member offsets, retaining explicit padding recorded in the validated module.
#[derive(Clone, Copy)]
struct Layout {
    size: u32,
    align: u32,
}

fn workgroup_layout(
    module: &naga::Module,
    ty: naga::Handle<naga::Type>,
    cache: &mut [Option<Layout>],
) -> Option<Layout> {
    use naga::TypeInner::*;
    if let Some(layout) = cache[ty.index()] {
        return Some(layout);
    }
    let vector = |n: u32, scalar: naga::Scalar| {
        let width = if scalar.kind == naga::ScalarKind::Bool {
            4
        } else {
            u32::from(scalar.width)
        };
        Layout {
            size: n * width,
            align: n.next_power_of_two() * width,
        }
    };
    let layout = match &module.types[ty].inner {
        Scalar(s) | Atomic(s) => vector(1, *s),
        Vector { size, scalar } => vector(*size as u32, *scalar),
        Matrix {
            columns,
            rows,
            scalar,
        } => {
            let col = vector(*rows as u32, *scalar);
            Layout {
                size: col
                    .size
                    .checked_next_multiple_of(col.align)?
                    .checked_mul(*columns as u32)?,
                align: col.align,
            }
        }
        Array {
            base,
            size: naga::ArraySize::Constant(n),
            stride,
        } => {
            let item = workgroup_layout(module, *base, cache)?;
            let stride = item
                .size
                .max(*stride)
                .checked_next_multiple_of(item.align)?;
            Layout {
                size: stride.checked_mul(n.get())?,
                align: item.align,
            }
        }
        Struct { members, span } => {
            let mut align = 1;
            let mut end = 0u32;
            for member in members {
                let field = workgroup_layout(module, member.ty, cache)?;
                align = align.max(field.align);
                end = end
                    .max(member.offset)
                    .checked_next_multiple_of(field.align)?
                    .checked_add(field.size)?;
            }
            Layout {
                size: end.max(*span).checked_next_multiple_of(align)?,
                align,
            }
        }
        _ => return None,
    };
    cache[ty.index()] = Some(layout);
    Some(layout)
}

/// WebGPU Core storage charge for a validated compute entry, rounded per reachable variable.
/// The validation info must be from this exact module.
pub fn core_workgroup_bytes(
    module: &naga::Module,
    info: &ModuleInfo,
    index: usize,
) -> Result<u32, String> {
    let entry = module
        .entry_points
        .get(index)
        .ok_or("invalid compute entry index")?;
    if entry.stage != naga::ShaderStage::Compute {
        return Err("expected a compute entry".into());
    }
    let mut cache = Vec::new();
    let name = &entry.name;
    if entry.workgroup_size_overrides.is_some() {
        return Err(format!(
            "compute entry {name} needs a fixed @workgroup_size for reflection"
        ));
    }
    let size = entry.workgroup_size;
    if size
        .into_iter()
        .zip([256, 256, 64])
        .any(|(axis, max)| !(1..=max).contains(&axis))
        || size
            .into_iter()
            .try_fold(1_u32, u32::checked_mul)
            .is_none_or(|n| n > 256)
    {
        return Err(format!(
            "{size:?} workgroup size exceeds WebGPU Core limits"
        ));
    }
    let usage = info.get_entry_point(index);
    let mut workgroup_storage_bytes = 0_u32;
    for (handle, var) in module.global_variables.iter() {
        if var.space != naga::AddressSpace::WorkGroup || usage[handle].is_empty() {
            continue;
        }
        cache.resize(module.types.len(), None);
        let layout = workgroup_layout(module, var.ty, &mut cache)
            .ok_or("compute workgroup storage size must be fixed and representable")?;
        workgroup_storage_bytes = layout
            .size
            .checked_next_multiple_of(16)
            .and_then(|bytes| workgroup_storage_bytes.checked_add(bytes))
            .ok_or("compute workgroup storage size overflow")?;
    }
    if workgroup_storage_bytes > 16_384 {
        return Err(format!(
            "{workgroup_storage_bytes} workgroup bytes exceeds WebGPU Core limits"
        ));
    }
    Ok(workgroup_storage_bytes)
}

/// Maximum UTF-8 byte length of a shader compiler diagnostic.
pub const MAX_DIAGNOSTIC_BYTES: usize = 8_192;
const MAX_ANNOTATED_SOURCE_BYTES: usize = 65_536;
const MAX_DIAGNOSTIC_SPANS: usize = 16;

/// Removes WGSL comments and redundant whitespace without rewriting tokens.
/// A comment separates tokens just like whitespace. Keep one newline across
/// nonempty lines, including line breaks inside nested block comments.
#[must_use]
pub fn minify_wgsl(source: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut depth = 0usize;
    let mut line_comment = false;
    let mut separator = None;
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                line_comment = false;
                separator = Some('\n');
            }
            _ if line_comment => {}
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                depth += 1;
                separator.get_or_insert(' ');
            }
            '*' if depth > 0 && chars.peek() == Some(&'/') => {
                chars.next();
                depth -= 1;
            }
            _ if depth > 0 => {}
            '/' if chars.peek() == Some(&'/') => line_comment = true,
            ' ' | '\t' => {
                separator.get_or_insert(' ');
            }
            _ => {
                if let Some(space) = separator.take()
                    && !output.is_empty()
                {
                    output.push(space);
                }
                output.push(c);
            }
        }
    }
    // Leave malformed input intact so the compiler still diagnoses it.
    if depth != 0 {
        source.to_owned()
    } else {
        output
    }
}

/// Check hook syntax before the owning material supplies uniforms, textures and stock symbols.
/// Naga resolves those names during parsing, so use the syntax tree here and Naga on assembly.
#[cfg(feature = "wesl")]
pub fn validate_hook_syntax(source: &str, hook: &str) -> Result<(), String> {
    use wesl::syntax::{GlobalDeclaration, TranslationUnit};
    let unit = source
        .parse::<TranslationUnit>()
        .map_err(|error| bounded_diagnostic(error.to_string()))?;
    if !unit.imports.is_empty() || !unit.global_directives.is_empty() {
        return Err("WGSL hooks cannot add imports or module-wide shader directives".into());
    }
    if !unit.global_declarations.iter().any(|decl| {
        matches!(decl.node(),
        GlobalDeclaration::Function(function) if function.ident.name().as_str() == hook)
    }) {
        return Err(format!("missing WGSL hook function {hook}"));
    }
    Ok(())
}

/// Parses complete WGSL source and bounds the compiler diagnostic.
pub fn parse_wgsl(source: &str) -> Result<naga::Module, String> {
    parse(source, |_| None)
}

pub fn parse(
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

/// Validates a parsed module with Naga's baseline WebGPU capabilities and Nara's
/// fragment and compute workgroup uniformity checks.
pub fn validate_wgsl(module: &naga::Module, source: &str) -> Result<ModuleInfo, String> {
    validate(module, source, |_| None)
}

pub fn validate(
    module: &naga::Module,
    source: &str,
    origin: impl Fn(usize) -> Option<String>,
) -> Result<ModuleInfo, String> {
    validate_with_capabilities(module, source, origin, Capabilities::empty())
}

/// Complete authored modules may use real half precision. The WGSL frontend enforces
/// the enable directive and device admission checks the feature before compilation.
pub fn validate_authored(
    module: &naga::Module,
    source: &str,
    origin: impl Fn(usize) -> Option<String>,
) -> Result<ModuleInfo, String> {
    validate_with_capabilities(module, source, origin, Capabilities::SHADER_FLOAT16)
}

/// Preserve bounded, source-mapped diagnostics and uniformity checks for every profile.
pub fn validate_with_capabilities(
    module: &naga::Module,
    source: &str,
    origin: impl Fn(usize) -> Option<String>,
    additional: Capabilities,
) -> Result<ModuleInfo, String> {
    let capabilities =
        Capabilities::default() | Capabilities::SHADER_FLOAT16_IN_FLOAT32 | additional;
    validate_exact(module, source, origin, capabilities)
}

// Stock shaders can require a stricter profile than authored modules, including
// an empty capability set. Keep the diagnostic and uniformity paths identical.
pub(crate) fn validate_exact(
    module: &naga::Module,
    source: &str,
    origin: impl Fn(usize) -> Option<String>,
    capabilities: Capabilities,
) -> Result<ModuleInfo, String> {
    let info = Validator::new(ValidationFlags::all(), capabilities)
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

/// Truncates a diagnostic at a UTF-8 boundary.
pub fn bounded_diagnostic(mut diagnostic: String) -> String {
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
#[path = "../tests/unit/wgsl.rs"]
mod tests;

#[test]
fn authored_half_preserves_validation_spans_and_origin() {
    for (directive, ty) in [("// baseline", "f32"), ("enable f16;", "f16")] {
        let source = format!(
            "{directive}\n@compute @workgroup_size(1) fn main() {{\n    let v = {ty}(1);\n    let bad = v + 1u;\n}}"
        );
        let module = parse_wgsl(&source).unwrap();
        let message = validate_authored(&module, &source, |offset| {
            assert!(source.is_char_boundary(offset));
            Some("effect.wesl:4".into())
        })
        .unwrap_err();
        assert!(
            message.contains("WESL source at effect.wesl:4"),
            "{message}"
        );
        assert!(
            message.contains("wgsl:4:") && message.contains("v + 1u"),
            "{message}"
        );
        assert!(message.len() <= MAX_DIAGNOSTIC_BYTES);
    }
}
