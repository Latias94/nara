use std::sync::Arc;

use nara_ecs::Component;
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::WeslSource;

mod shader;

#[doc(hidden)]
pub use nara_render_core::material::__macro_support;
pub use nara_render_core::material::{
    MaterialDeclarationError, MaterialParameterKind, MaterialParameterLayout,
    MaterialParameterValue, MaterialParameterValues, MaterialParameters, MaterialUniformField,
    Vec2, Vec3, Vec4,
};

pub(crate) const MATERIAL_BIND_GROUP: u32 = 3;
pub(crate) const MATERIAL_UNIFORM_BINDING: u32 = 0;

/// A shader extension for the stock PBR mesh pipeline. Attach it alongside a `Mesh3d` and
/// its `StandardMaterial` to modify the scene-linear color returned by the lighting model.
#[derive(Debug, Clone, Component)]
pub struct Material3d {
    source: Arc<str>,
    digest: [u8; 32],
    uniform: Option<Arc<MaterialUniform>>,
}

impl Material3d {
    /// Compiles a WGSL function with signature `fn material_color(input: MaterialInput) -> vec3f`.
    /// Its inputs include `world_position`, `world_normal`, `uv0`, `uv1`, `base_color`,
    /// `shaded_color`, `roughness`, and `metallic`. Stock alpha and shadow coverage apply.
    /// The extension may define helper functions and private globals. Additional bindings,
    /// shader stages, pipeline overrides and `discard` in the color hook are rejected.
    pub fn from_wgsl(source: &str) -> Result<Self, Material3dShaderError> {
        let source = shader::compile(source, None)?;
        Ok(Self::new(source, None))
    }

    /// Compiles the same color hook with typed fields from [`MaterialParameters`].
    ///
    /// Use `material_parameters.field_name` in WGSL. Nara declares the struct and the uniform
    /// at group 3 binding 0 from the encase layout. For example, a Rust field named `tint`
    /// can be read as `material_parameters.tint` regardless of its semantic ID.
    /// The same color-hook rules as [`Self::from_wgsl`] apply.
    pub fn from_parameters<T: MaterialParameters>(
        source: &str,
        parameters: &T,
    ) -> Result<Self, Material3dShaderError> {
        Self::from_parameters_with(parameters, |layout| shader::compile(source, Some(layout)))
    }

    /// Lowers a WESL color hook with the same interface and coverage rules as [`Self::from_wgsl`].
    ///
    /// The hook can use the stock `MaterialInput` type and import helpers such as
    /// `nara::pbr::brdf::fresnel`. `read_import` receives the asset-root-relative path and
    /// remaining byte limit of each project module. Engine imports resolve internally.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(
        source: WeslSource<'_>,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, Material3dShaderError> {
        let source = shader::compile_wesl(source, None, read_import)?;
        Ok(Self::new(source, None))
    }

    /// Lowers a WESL color hook that reads the generated uniform described by [`Self::from_parameters`].
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl_parameters<T: MaterialParameters>(
        source: WeslSource<'_>,
        parameters: &T,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, Material3dShaderError> {
        Self::from_parameters_with(parameters, |layout| {
            shader::compile_wesl(source, Some(layout), read_import)
        })
    }

    fn from_parameters_with<T: MaterialParameters>(
        parameters: &T,
        compile: impl FnOnce(&MaterialParameterLayout) -> Result<String, Material3dShaderError>,
    ) -> Result<Self, Material3dShaderError> {
        let layout = Arc::new(T::parameter_layout()?);
        let source = compile(layout.as_ref())?;
        let uniform = Arc::new(MaterialUniform::from_typed(layout, parameters)?);
        Ok(Self::new(source, Some(uniform)))
    }

    fn new(source: String, uniform: Option<Arc<MaterialUniform>>) -> Self {
        Self {
            digest: *blake3::hash(source.as_bytes()).as_bytes(),
            source: source.into(),
            uniform,
        }
    }

    /// Returns current values keyed by their stable semantic IDs, if parameters were supplied.
    #[must_use]
    pub fn parameter_values(&self) -> Option<&MaterialParameterValues> {
        self.uniform.as_ref().map(|uniform| &uniform.values)
    }

    /// Reconstructs the supplied parameter layout as a typed Rust value.
    pub fn read_parameters<T: MaterialParameters>(&self) -> Result<T, Material3dShaderError> {
        let uniform = self.uniform()?;
        uniform.check_layout::<T>()?;
        Ok(T::from_parameter_values(&uniform.values)?)
    }

    /// Replaces the typed values for the admitted layout and keeps the same shader pipeline.
    pub fn set_parameters<T: MaterialParameters>(
        &mut self,
        parameters: &T,
    ) -> Result<(), Material3dShaderError> {
        let uniform = self.uniform()?;
        uniform.check_layout::<T>()?;
        let replacement = MaterialUniform::from_typed(uniform.layout.clone(), parameters)?;
        self.uniform = Some(Arc::new(replacement));
        Ok(())
    }

    /// Replaces the complete semantic value set after checking IDs, types, and finite values.
    pub fn set_parameter_values(
        &mut self,
        values: MaterialParameterValues,
    ) -> Result<(), Material3dShaderError> {
        let replacement = MaterialUniform::new(self.uniform()?.layout.clone(), values)?;
        self.uniform = Some(Arc::new(replacement));
        Ok(())
    }

    /// Returns the BLAKE3 pipeline identity of the assembled WGSL, including its uniform ABI.
    #[must_use]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Returns the exact optional uniform bytes. Cloning the `Arc` yields an owned key
    /// whose equality and hash use the encoded bytes, including padding and signed zero.
    #[must_use]
    pub fn uniform_data(&self) -> Option<&Arc<[u8]>> {
        self.uniform.as_ref().map(|uniform| &uniform.data)
    }

    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    fn uniform(&self) -> Result<&MaterialUniform, Material3dShaderError> {
        self.uniform
            .as_deref()
            .ok_or(Material3dShaderError::MissingParameters)
    }
}

#[derive(Debug)]
struct MaterialUniform {
    layout: Arc<MaterialParameterLayout>,
    values: MaterialParameterValues,
    data: Arc<[u8]>,
}

impl MaterialUniform {
    fn new(
        layout: Arc<MaterialParameterLayout>,
        values: MaterialParameterValues,
    ) -> Result<Self, MaterialDeclarationError> {
        let data = layout.encode(&values)?.into();
        Ok(Self {
            layout,
            values,
            data,
        })
    }

    fn from_typed<T: MaterialParameters>(
        layout: Arc<MaterialParameterLayout>,
        parameters: &T,
    ) -> Result<Self, Material3dShaderError> {
        let uniform = Self::new(layout, parameters.parameter_values()?)?;
        if parameters.encode_uniform()?.as_slice() != uniform.data.as_ref() {
            return Err(Material3dShaderError::ParameterEncoding);
        }
        Ok(uniform)
    }

    fn check_layout<T: MaterialParameters>(&self) -> Result<(), Material3dShaderError> {
        if T::parameter_layout()? != *self.layout {
            return Err(Material3dShaderError::ParameterLayout);
        }
        Ok(())
    }
}

/// Failure to admit a custom 3D shader or read or update its typed parameters.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material3dShaderError {
    #[error("the material extension exceeds 64 KiB")]
    TooLarge,
    #[error(
        "the material extension declares or uses resources or stages outside the PBR fragment interface"
    )]
    Interface,
    #[error("material_color and its helpers must preserve stock fragment coverage")]
    FragmentDiscard,
    #[error("{0}")]
    Invalid(String),
    #[error("the material shader has no parameter uniform")]
    MissingParameters,
    #[error("the Rust parameter layout differs from the admitted material layout")]
    ParameterLayout,
    #[error("the Rust uniform encoding differs from the encoded semantic values")]
    ParameterEncoding,
    #[error(transparent)]
    Parameters(#[from] MaterialDeclarationError),
}

#[cfg(test)]
mod tests;
