//! WGSL assembly and Naga validation for renderer-owned material contracts.

use std::error::Error;
use std::fmt::{self, Write as _};

use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};
use naga::{Module, Scalar, ShaderStage, TypeInner, VectorSize};

use super::{MaterialParameterKind, MaterialParameterLayout};

/// Maximum UTF-8 byte length of a material compiler diagnostic.
pub const MAX_DIAGNOSTIC_BYTES: usize = 8_192;
const MAX_ANNOTATED_SOURCE_BYTES: usize = 16_384;
const MAX_DIAGNOSTIC_SPANS: usize = 16;

/// Counts bytes written by shader assembly and rejects writes above the source limit.
pub struct SourceByteCount {
    bytes: usize,
    limit: usize,
}

impl SourceByteCount {
    pub const fn new(limit: usize) -> Self {
        Self { bytes: 0, limit }
    }

    pub const fn bytes(&self) -> usize {
        self.bytes
    }
}

impl fmt::Write for SourceByteCount {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.bytes = self
            .bytes
            .checked_add(value.len())
            .filter(|size| *size <= self.limit)
            .ok_or(fmt::Error)?;
        Ok(())
    }
}

/// Writes a `MaterialParameters` struct and its `material_parameters` uniform.
pub fn write_parameter_uniform(
    writer: &mut impl fmt::Write,
    layout: &MaterialParameterLayout,
    group: u32,
    binding: u32,
) -> fmt::Result {
    writer.write_str("\nstruct MaterialParameters {\n")?;
    for field in layout.fields() {
        writeln!(writer, "    {}: {},", field.name(), wgsl_type(field.kind()))?;
    }
    writeln!(writer, "}};\n\n@group({group}) @binding({binding})")?;
    writer.write_str("var<uniform> material_parameters: MaterialParameters;\n")
}

/// Returns the WGSL spelling emitted for a supported parameter kind.
pub const fn wgsl_type(kind: MaterialParameterKind) -> &'static str {
    match kind {
        MaterialParameterKind::F32 => "f32",
        MaterialParameterKind::I32 => "i32",
        MaterialParameterKind::U32 => "u32",
        MaterialParameterKind::Vec2 => "vec2<f32>",
        MaterialParameterKind::Vec3 => "vec3<f32>",
        MaterialParameterKind::Vec4 => "vec4<f32>",
    }
}

/// Maps a compiler-observed scalar or vector type to the shared material ABI.
pub fn parameter_kind(inner: &TypeInner) -> Option<MaterialParameterKind> {
    match inner {
        TypeInner::Scalar(Scalar::F32) => Some(MaterialParameterKind::F32),
        TypeInner::Scalar(Scalar::I32) => Some(MaterialParameterKind::I32),
        TypeInner::Scalar(Scalar::U32) => Some(MaterialParameterKind::U32),
        TypeInner::Vector {
            size,
            scalar: Scalar::F32,
        } => Some(match size {
            VectorSize::Bi => MaterialParameterKind::Vec2,
            VectorSize::Tri => MaterialParameterKind::Vec3,
            VectorSize::Quad => MaterialParameterKind::Vec4,
        }),
        _ => None,
    }
}

/// Checks the complete `MaterialParameters` type against its encase layout.
pub fn validate_parameter_uniform(
    layout: &MaterialParameterLayout,
    module: &Module,
    uniform: naga::Handle<naga::Type>,
) -> Result<(), String> {
    let uniform = &module.types[uniform];
    let TypeInner::Struct { members, span } = &uniform.inner else {
        return Err("material_parameters must have struct type MaterialParameters".to_owned());
    };
    if uniform.name.as_deref() != Some("MaterialParameters")
        || members.len() != layout.fields().len()
    {
        return Err(
            "MaterialParameters name and member count must match the declaration".to_owned(),
        );
    }
    if *span != layout.byte_size() {
        return Err(format!(
            "MaterialParameters span {span} does not match declared uniform size {}",
            layout.byte_size()
        ));
    }
    for (index, (member, field)) in members.iter().zip(layout.fields()).enumerate() {
        if member.name.as_deref() != Some(field.name())
            || member.binding.is_some()
            || parameter_kind(&module.types[member.ty].inner) != Some(field.kind())
        {
            return Err(format!(
                "MaterialParameters member {index} name or type does not match the declared field"
            ));
        }
        if member.offset != field.offset() {
            return Err(format!(
                "MaterialParameters member {index} offset {} does not match declared offset {}",
                member.offset,
                field.offset()
            ));
        }
    }
    Ok(())
}

/// Checks the complete set of compiler-observed entry-point names and stages.
pub fn has_exact_entry_points(
    module: &Module,
    expected: &[(impl AsRef<str>, ShaderStage)],
) -> bool {
    module.entry_points.len() == expected.len()
        && expected.iter().all(|(name, stage)| {
            module
                .entry_points
                .iter()
                .any(|entry| entry.name == name.as_ref() && entry.stage == *stage)
        })
}

/// Parses complete WGSL source and bounds the compiler diagnostic.
pub fn parse_wgsl(source: &str) -> Result<Module, String> {
    naga::front::wgsl::parse_str(source).map_err(|error| {
        if source.len() <= MAX_ANNOTATED_SOURCE_BYTES
            && error.labels().len() <= MAX_DIAGNOSTIC_SPANS
            && error.notes().len() <= MAX_DIAGNOSTIC_SPANS
        {
            bounded_diagnostic(error.emit_to_string(source))
        } else {
            compiler_summary(&error, error.location(source))
        }
    })
}

/// Validates a parsed module with all checks and no optional shader capabilities.
pub fn validate_wgsl(module: &Module, source: &str) -> Result<ModuleInfo, String> {
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(module)
        .map_err(|error| {
            if source.len() <= MAX_ANNOTATED_SOURCE_BYTES
                && error.spans().len() <= MAX_DIAGNOSTIC_SPANS
            {
                bounded_diagnostic(error.emit_to_string(source))
            } else {
                compiler_summary(&error, error.location(source))
            }
        })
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

fn bounded_diagnostic(mut diagnostic: String) -> String {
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
    fn diagnostic_truncation_preserves_utf8_boundaries() {
        let truncated = bounded_diagnostic("界".repeat(MAX_DIAGNOSTIC_BYTES));
        assert!(truncated.len() <= MAX_DIAGNOSTIC_BYTES);
        assert!(truncated.ends_with("[diagnostic truncated]"));
    }
}
