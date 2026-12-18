//! WGSL assembly and Naga validation for renderer-owned material contracts.

use std::fmt;

#[cfg(feature = "shader-reflect")]
use naga::{Module, Scalar, ShaderStage, TypeInner, VectorSize};

use super::{MaterialParameterKind, MaterialParameterLayout};

#[cfg(feature = "shader-reflect")]
pub use crate::shader::wgsl::{MAX_DIAGNOSTIC_BYTES, parse_wgsl, validate_wgsl};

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
#[cfg(feature = "shader-reflect")]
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
#[cfg(feature = "shader-reflect")]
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
#[cfg(feature = "shader-reflect")]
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
