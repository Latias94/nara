//! Shader preparation and immutable material generations.

use std::{collections::BTreeMap, fmt, sync::Arc};

use nara_asset::{AssetPath, TextureRef};
use nara_ecs::Component;
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::{LoweredWesl, WeslSource, lower_wesl};

use crate::material::{
    Material2dDeclaration, MaterialBindingError, MaterialBindings, MaterialParameterValue,
    MaterialParameterValues, MaterialParameters, MaterialShaderArtifact,
};

#[cfg(feature = "shader-reflect")]
use crate::material::ShaderCompileError;

mod mesh;
pub use mesh::{Mesh2dMaterialError, Mesh2dMaterialExtension, WebGpuFallbackPolicy};
mod setters;
#[cfg(feature = "shader-reflect")]
mod updates;
#[cfg(feature = "shader-reflect")]
pub use updates::{
    Material2dLibrary, MaterialShaderInputObservation, MaterialUpdateError,
    PreparedMaterial2dUpdate,
};

/// One source actually returned by the caller's scoped reader before Shader assembly.
#[derive(Clone)]
pub struct MaterialShaderInput {
    path: AssetPath,
    source: Arc<str>,
    digest: [u8; 32],
}

impl fmt::Debug for MaterialShaderInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MaterialShaderInput")
            .field("path", &self.path)
            .field("source", &self.source)
            .field("digest", &self.digest)
            .finish()
    }
}

impl PartialEq for MaterialShaderInput {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.source == other.source && self.digest == other.digest
    }
}

impl Eq for MaterialShaderInput {}

impl MaterialShaderInput {
    #[cfg(feature = "shader-reflect")]
    fn new(path: AssetPath, source: Arc<str>) -> Self {
        Self {
            path,
            digest: *blake3::hash(source.as_bytes()).as_bytes(),
            source,
        }
    }

    #[must_use]
    pub fn path(&self) -> &AssetPath {
        &self.path
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

/// A read attempt; an unavailable source has no content digest.
#[derive(Debug)]
struct Generation {
    sequence: u64,
    declaration: Arc<Material2dDeclaration>,
    shader: MaterialShaderArtifact,
    inputs: Box<[MaterialShaderInput]>,
}

/// One exact admitted declaration, binding ABI, Shader artifact and source cut.
///
/// Clones retain this generation after another is published or the library is dropped. Sequence
/// numbers are local observations; only the original prepared update can publish into a library.
#[derive(Clone)]
pub struct Material2dGeneration {
    inner: Arc<Generation>,
}

impl fmt::Debug for Material2dGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Material2dGeneration")
            .field("inner", &self.inner)
            .finish()
    }
}

impl PartialEq for Material2dGeneration {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for Material2dGeneration {}

impl std::hash::Hash for Material2dGeneration {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&Arc::as_ptr(&self.inner), state);
    }
}

impl Material2dGeneration {
    /// Compiles an independent immutable generation without publication or source observations.
    ///
    /// Sequence zero identifies a value constructed outside the code-first library. The supplied
    /// body is compiled by the same stock assembly and Naga interface authority as library edits.
    #[cfg(feature = "shader-reflect")]
    pub fn from_shader_source(
        declaration: Material2dDeclaration,
        body: &str,
    ) -> Result<Self, ShaderCompileError> {
        let shader = MaterialShaderArtifact::compile(&declaration, body)?;
        Ok(Self::standalone(declaration, shader))
    }

    /// Lowers a WESL hook and validates it against the stock 2D material interface.
    ///
    /// `read_import` supplies project module sources within the requested byte budget.
    /// The hook has the same signature and bindings as [`MaterialShaderArtifact::compile`].
    /// The resulting generation has sequence zero and retains the lowered WGSL.
    ///
    /// # Errors
    ///
    /// Returns an error if lowering fails or the assembled shader fails Naga or ABI validation.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(
        declaration: Material2dDeclaration,
        source: WeslSource<'_>,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, ShaderCompileError> {
        let lowered = lower_wesl(source, read_import)
            .map_err(|error| ShaderCompileError::Wesl(error.to_string()))?;
        Self::from_lowered_wesl(declaration, &lowered)
    }

    #[cfg(feature = "shader-wesl")]
    pub(crate) fn from_lowered_wesl(
        declaration: Material2dDeclaration,
        lowered: &LoweredWesl,
    ) -> Result<Self, ShaderCompileError> {
        let shader = MaterialShaderArtifact::compile_lowered_wesl(&declaration, lowered)?;
        Ok(Self::standalone(declaration, shader))
    }

    pub(super) fn standalone(
        declaration: Material2dDeclaration,
        shader: MaterialShaderArtifact,
    ) -> Self {
        Self {
            inner: Arc::new(Generation {
                sequence: 0,
                declaration: Arc::new(declaration),
                shader,
                inputs: Box::new([]),
            }),
        }
    }

    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.inner.sequence
    }

    #[must_use]
    pub fn declaration(&self) -> &Material2dDeclaration {
        &self.inner.declaration
    }

    #[must_use]
    pub fn shader(&self) -> &MaterialShaderArtifact {
        &self.inner.shader
    }

    #[must_use]
    pub fn inputs(&self) -> &[MaterialShaderInput] {
        &self.inner.inputs
    }

    /// Joins typed values to this exact declaration through the dynamic-value encoder.
    pub fn bind<T: MaterialParameters>(
        &self,
        parameters: &T,
        textures: BTreeMap<String, TextureRef>,
    ) -> Result<ShaderMaterial2d, MaterialBindingError> {
        if T::parameter_layout()? != *self.declaration().parameters() {
            return Err(MaterialBindingError::ParameterLayout);
        }
        let binding = self.bind_values(parameters.parameter_values()?, textures)?;
        if parameters.encode_uniform()? != binding.uniform_bytes() {
            return Err(MaterialBindingError::ParameterEncoding);
        }
        Ok(binding)
    }

    /// Binds the uniform and textures of a derived material to this shader generation.
    pub fn bind_material<B: MaterialBindings>(
        &self,
        material: &B,
    ) -> Result<ShaderMaterial2d, MaterialBindingError> {
        let textures = material.textures();
        if textures.len() != B::TEXTURES.len() {
            return Err(MaterialBindingError::TextureFields);
        }
        let textures = B::TEXTURES
            .iter()
            .zip(textures)
            .map(|(field, texture)| (field.id.to_owned(), texture))
            .collect();
        self.bind(material.parameters(), textures)
    }

    /// Resolves stable semantic field IDs without consulting the current library generation.
    pub fn bind_values(
        &self,
        parameters: MaterialParameterValues,
        textures: BTreeMap<String, TextureRef>,
    ) -> Result<ShaderMaterial2d, MaterialBindingError> {
        let declaration = self.declaration();
        if textures.len() != declaration.textures().len()
            || declaration
                .textures()
                .iter()
                .any(|field| !textures.contains_key(field.id()))
        {
            return Err(MaterialBindingError::TextureFields);
        }
        let uniform = declaration.parameters().encode(&parameters)?;
        Ok(ShaderMaterial2d {
            extension: Mesh2dMaterialExtension::Fragment,
            fallback: WebGpuFallbackPolicy::Stock,
            generation: self.clone(),
            animation: None,
            values: Arc::new(BindingValues {
                parameters,
                uniform: uniform.into_boxed_slice(),
                textures,
            }),
        })
    }
}

/// Copy-on-write per-draw values and typed resources bound to one immutable generation.
/// Typed setters use stable field IDs and report whether the encoded binding changed.
/// Existing snapshots retain their original uniforms and textures.
///
/// The consuming render domain resolves handles to exact prepared Image captures; this value
/// does not allocate native resources or make a GPU submission.
#[derive(Debug, Clone, PartialEq, Component)]
pub struct ShaderMaterial2d {
    extension: Mesh2dMaterialExtension,
    fallback: WebGpuFallbackPolicy,
    generation: Material2dGeneration,
    values: Arc<BindingValues>,
    animation: Option<Arc<AnimationBinding>>,
}

#[derive(Debug, PartialEq)]
struct AnimationBinding {
    base: Arc<BindingValues>,
    overrides: nara_render_data::material_animation::ShaderOverrides,
}

#[derive(Clone, Debug, PartialEq)]
struct BindingValues {
    parameters: MaterialParameterValues,
    uniform: Box<[u8]>,
    textures: BTreeMap<String, TextureRef>,
}

use nara_render_data::{MaterialParameterOverrides, MaterialParameterValue as Value};

pub(crate) fn semantic(value: &MaterialParameterValue) -> Value {
    match *value {
        MaterialParameterValue::F32(v) => Value::F32(v),
        MaterialParameterValue::I32(v) => Value::I32(v),
        MaterialParameterValue::U32(v) => Value::U32(v),
        MaterialParameterValue::Vec2(v) => Value::Vec2(v.into()),
        MaterialParameterValue::Vec3(v) => Value::Vec3(v.into()),
        MaterialParameterValue::Vec4(v) => Value::Vec4(v.into()),
    }
}

fn compatible(value: Value, old: &MaterialParameterValue) -> Option<MaterialParameterValue> {
    let new = match value {
        Value::F32(v) => MaterialParameterValue::F32(v),
        Value::I32(v) => MaterialParameterValue::I32(v),
        Value::U32(v) => MaterialParameterValue::U32(v),
        Value::Vec2(v) => MaterialParameterValue::Vec2(v.to_array()),
        Value::Vec3(v) => MaterialParameterValue::Vec3(v.to_array()),
        Value::Vec4(v) => MaterialParameterValue::Vec4(v.to_array()),
        Value::Color(c) => MaterialParameterValue::Vec4([c.r, c.g, c.b, c.a]),
    };
    (new.kind() == old.kind()).then_some(new)
}

impl ShaderMaterial2d {
    /// Rebinds matching IDs against this generation, preserving textures and the source binding.
    pub fn with_overrides(&self, overrides: &MaterialParameterOverrides) -> Self {
        self.apply_parameters(&overrides.shader_overrides())
    }

    fn apply_parameters(
        &self,
        overrides: &nara_render_data::material_animation::ShaderOverrides,
    ) -> Self {
        overrides
            .shader_values(self.parameters(), semantic, compatible)
            .and_then(|values| {
                self.generation
                    .bind_values(values, self.textures().clone())
                    .ok()
                    .map(|mut value| {
                        value.extension = self.extension;
                        value.fallback = self.fallback;
                        value
                    })
            })
            .unwrap_or_else(|| self.clone())
    }

    #[cfg(feature = "sprite-render")]
    pub(crate) fn capture_overrides(&self, overrides: &MaterialParameterOverrides) -> Self {
        let overrides = overrides.shader_overrides();
        if overrides.is_empty() {
            return self.clone();
        }
        let mut binding = self.apply_parameters(&overrides);
        binding.animation = Some(Arc::new(AnimationBinding {
            base: self.values.clone(),
            overrides,
        }));
        binding
    }

    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    pub(crate) fn fallback_binding(&self, candidate: &Self) -> Option<Self> {
        if self.animation.is_none() && candidate.animation.is_none() {
            return None;
        }
        let base = Self {
            extension: self.extension,
            fallback: self.fallback,
            generation: self.generation.clone(),
            values: self
                .animation
                .as_ref()
                .map_or(&self.values, |a| &a.base)
                .clone(),
            animation: None,
        };
        Some(match &candidate.animation {
            Some(animation) => base.apply_parameters(&animation.overrides),
            None => base,
        })
    }

    #[must_use]
    pub fn generation(&self) -> &Material2dGeneration {
        &self.generation
    }

    #[must_use]
    pub fn parameters(&self) -> &MaterialParameterValues {
        &self.values.parameters
    }

    // The shared GPU layout always has a dynamic binding 0. Reserve one aligned word
    // for parameterless draws without exposing a field or declaring a WGSL resource.
    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    pub(crate) fn gpu_uniform(&self) -> &[u8] {
        match self.uniform_bytes() {
            [] => &[0; 4],
            bytes => bytes,
        }
    }

    #[must_use]
    pub fn uniform_bytes(&self) -> &[u8] {
        &self.values.uniform
    }

    #[must_use]
    pub fn textures(&self) -> &BTreeMap<String, TextureRef> {
        &self.values.textures
    }
}
