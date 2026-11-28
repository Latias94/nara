use std::sync::Arc;

use naga::valid::{Capabilities, ValidationFlags, Validator};
use nara_ecs::Component;

const PBR: &str = include_str!("gpu/pbr.wgsl");
pub(crate) const STOCK_SHADER: &str = concat!(
    include_str!("gpu/pbr.wgsl"),
    "\nfn material_color(input: MaterialInput) -> vec3f { return input.shaded_color; }\n",
);

/// A shader extension for the stock PBR mesh pipeline. Attach it alongside a `Mesh3d` and
/// its `StandardMaterial` to modify the scene-linear color returned by the lighting model.
#[derive(Debug, Clone, Component)]
pub struct Material3d {
    source: Arc<str>,
    digest: [u8; 32],
}

impl Material3d {
    /// Compiles a WGSL function with signature `fn material_color(input: MaterialInput) -> vec3f`.
    /// Its inputs include `world_position`, `world_normal`, `uv0`, `uv1`, `base_color`,
    /// `shaded_color`, `roughness`, and `metallic`. Stock alpha and shadow coverage apply.
    /// Additional bindings and shader stages are rejected.
    pub fn from_wgsl(source: &str) -> Result<Self, Material3dShaderError> {
        if source.len() > 64 * 1024 {
            return Err(Material3dShaderError::TooLarge);
        }
        let assembled = format!("{PBR}\n{source}");
        let module = naga::front::wgsl::parse_str(&assembled)
            .map_err(|error| Material3dShaderError::Invalid(error.emit_to_string(&assembled)))?;
        let is_extension = |span: naga::Span| {
            span.to_range()
                .is_some_and(|range| range.start >= PBR.len())
        };
        if module.global_variables.iter().any(|(handle, variable)| {
            variable.binding.is_some() && is_extension(module.global_variables.get_span(handle))
        }) || module.entry_points.len() != 8
        {
            return Err(Material3dShaderError::Interface);
        }
        Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .map_err(|error| Material3dShaderError::Invalid(error.emit_to_string(&assembled)))?;
        Ok(Self {
            source: assembled.into(),
            digest: *blake3::hash(source.as_bytes()).as_bytes(),
        })
    }

    pub(crate) const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub(crate) fn source(&self) -> &str {
        &self.source
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material3dShaderError {
    #[error("the material extension exceeds 64 KiB")]
    TooLarge,
    #[error("the material extension declares an additional resource binding or stage")]
    Interface,
    #[error("{0}")]
    Invalid(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_extensions_compile_against_the_stock_interface() {
        let hook = "fn material_color(input: MaterialInput) -> vec3f { return input.shaded_color * input.roughness; }";
        assert!(Material3d::from_wgsl(hook).is_ok());
        let bound = format!("@group(3) @binding(0) var<uniform> extra: vec4f;\n{hook}");
        assert!(matches!(
            Material3d::from_wgsl(&bound),
            Err(Material3dShaderError::Interface)
        ));
        let unresolved =
            "fn material_color(input: MaterialInput) -> vec3f { return input.unknown; }";
        assert!(matches!(
            Material3d::from_wgsl(unresolved),
            Err(Material3dShaderError::Invalid(_))
        ));
    }
}
