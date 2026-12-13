use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nara_asset::{
    TextureRef,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_ecs::Component;
#[cfg(feature = "shader-wesl")]
use nara_pbr_shader::compile_material_3d_wesl;
use nara_pbr_shader::{CompiledMaterial3d, compile_material_3d};
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::WeslSource;

mod extension;
mod live;
mod resources;
pub use extension::MaterialExtension;
pub(crate) use live::LiveMaterialSnapshots;
use live::LiveShader;
use resources::MaterialResources;
pub(crate) use resources::{CustomResource, binding_kind_name};

pub use nara_pbr_shader::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3dBindingKind, Material3dOptions,
    Material3dResourceLayout, Material3dShaderAsset, MaterialLayoutTier, ShaderCompileError,
};
#[doc(hidden)]
pub use nara_render_core::material::__macro_support;
pub use nara_render_core::material::{
    MaterialBindingError, MaterialBindings, MaterialDeclarationError, MaterialParameterKind,
    MaterialParameterLayout, MaterialParameterValue, MaterialParameterValues, MaterialParameters,
    MaterialUniformField, Vec2, Vec3, Vec4,
};

pub(crate) const MATERIAL_BIND_GROUP: u32 = 3;
const PARAMETERS_BINDING: u32 = 0;
const STORAGE_BINDING: u32 = 1;
static NEXT_MATERIAL_GEN: AtomicU64 = AtomicU64::new(1);

/// Versioned vertex displacement, surface, and lighting hooks for a `Mesh3d`.
/// Attach alongside `StandardMaterial` to supply the stock surface inputs.
#[derive(Debug, Clone, Component)]
pub struct Material3d {
    shader: Arc<CompiledMaterial3d>,
    live_shader: Option<LiveShader>,
    uniform: Option<Arc<MaterialUniform>>,
    resources: Arc<MaterialResources>,
    material_gen: u64,
}

impl Material3d {
    /// Compiles WGSL containing at least one of `vertex_displace`, `surface_override`,
    /// and `lighting_custom`. The default tier is [`MaterialLayoutTier::FullPbr`].
    pub fn from_wgsl(source: &str) -> Result<Self, ShaderCompileError> {
        Self::from_wgsl_with_options(source, Material3dOptions::default())
    }

    /// Compiles WGSL with the specified layout tier, bounds padding, and scene color access.
    pub fn from_wgsl_with_options(
        source: &str,
        options: Material3dOptions,
    ) -> Result<Self, ShaderCompileError> {
        Ok(Self::new(compile_material_3d(source, None, options)?, None))
    }

    /// Compiles WGSL with `material_parameters` generated from [`MaterialParameters`].
    pub fn from_parameters<T: MaterialParameters>(
        source: &str,
        parameters: &T,
    ) -> Result<Self, MaterialBuildError> {
        Self::from_parameters_with_options(source, parameters, Material3dOptions::default())
    }

    /// Compiles WGSL and generates the parameter uniform for the specified material options.
    pub fn from_parameters_with_options<T: MaterialParameters>(
        source: &str,
        parameters: &T,
        options: Material3dOptions,
    ) -> Result<Self, MaterialBuildError> {
        Self::from_parameters_with(parameters, |layout| {
            compile_material_3d(source, Some(layout), options)
        })
    }

    /// Lowers a WESL material. `read_import` receives the asset-root-relative module path
    /// and remaining byte limit. Engine imports resolve internally.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(
        source: WeslSource<'_>,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, ShaderCompileError> {
        Self::from_wesl_with_options(source, Material3dOptions::default(), read_import)
    }

    /// Lowers a WESL material with the specified options.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl_with_options(
        source: WeslSource<'_>,
        options: Material3dOptions,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, ShaderCompileError> {
        Ok(Self::new(
            compile_material_3d_wesl(source, None, options, read_import)?,
            None,
        ))
    }

    /// Lowers a WESL material with the generated parameter uniform.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl_parameters<T: MaterialParameters>(
        source: WeslSource<'_>,
        parameters: &T,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, MaterialBuildError> {
        Self::from_wesl_parameters_with_options(
            source,
            parameters,
            Material3dOptions::default(),
            read_import,
        )
    }

    /// Lowers a WESL material and generates the parameter uniform for the specified options.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl_parameters_with_options<T: MaterialParameters>(
        source: WeslSource<'_>,
        parameters: &T,
        options: Material3dOptions,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Result<Self, MaterialBuildError> {
        Self::from_parameters_with(parameters, |layout| {
            compile_material_3d_wesl(source, Some(layout), options, read_import)
        })
    }

    /// Instantiates an admitted NM3S shader. Supply any declared custom bindings before drawing.
    #[must_use]
    pub fn from_cooked(asset: &Material3dShaderAsset) -> Self {
        Self::new(asset.compiled().clone(), None)
    }

    /// Instantiates a cooked shader using a Rust parameter layout matching its reflected uniform.
    pub fn from_cooked_parameters<T: MaterialParameters>(
        asset: &Material3dShaderAsset,
        parameters: &T,
    ) -> Result<Self, MaterialBindingError> {
        let reflected = Self::cooked_layout(asset)?;
        let layout = Arc::new(T::parameter_layout()?);
        if !matching_parameters(asset.compiled(), &reflected, &layout) {
            return Err(MaterialBindingError::ParameterLayout);
        }
        let uniform = MaterialUniform::from_typed(layout, parameters)?;
        Ok(Self::new(asset.compiled().clone(), Some(Arc::new(uniform))))
    }

    /// Instantiates a cooked shader with parameter values keyed by its reflected field IDs.
    pub fn from_cooked_with_values(
        asset: &Material3dShaderAsset,
        values: MaterialParameterValues,
    ) -> Result<Self, MaterialBindingError> {
        let uniform = MaterialUniform::new(Self::cooked_layout(asset)?, values)?;
        Ok(Self::new(asset.compiled().clone(), Some(Arc::new(uniform))))
    }

    fn cooked_layout(
        asset: &Material3dShaderAsset,
    ) -> Result<Arc<MaterialParameterLayout>, MaterialBindingError> {
        asset
            .compiled()
            .parameter_layout()
            .cloned()
            .map(Arc::new)
            .ok_or(MaterialBindingError::MissingParameters)
    }

    fn from_parameters_with<T: MaterialParameters>(
        parameters: &T,
        compile: impl FnOnce(&MaterialParameterLayout) -> Result<CompiledMaterial3d, ShaderCompileError>,
    ) -> Result<Self, MaterialBuildError> {
        let layout = Arc::new(T::parameter_layout().map_err(MaterialBindingError::from)?);
        let shader = compile(&layout)?;
        let uniform = Arc::new(MaterialUniform::from_typed(layout, parameters)?);
        Ok(Self::new(shader, Some(uniform)))
    }

    fn new(shader: CompiledMaterial3d, uniform: Option<Arc<MaterialUniform>>) -> Self {
        Self {
            shader: Arc::new(shader),
            live_shader: None,
            uniform,
            resources: Arc::default(),
            material_gen: next_material_gen(),
        }
    }

    /// Returns current values keyed by their stable semantic IDs, if parameters were supplied.
    #[must_use]
    pub fn parameter_values(&self) -> Option<&MaterialParameterValues> {
        self.uniform.as_ref().map(|uniform| &uniform.values)
    }

    /// Reconstructs the supplied parameter layout as a typed Rust value.
    pub fn read_parameters<T: MaterialParameters>(&self) -> Result<T, MaterialBindingError> {
        let uniform = self.uniform()?;
        uniform.check_layout::<T>()?;
        Ok(T::from_parameter_values(&uniform.values)?)
    }

    /// Replaces the typed values for the admitted layout and keeps the same shader pipeline.
    pub fn set_parameters<T: MaterialParameters>(
        &mut self,
        parameters: &T,
    ) -> Result<(), MaterialBindingError> {
        let uniform = self.uniform()?;
        uniform.check_layout::<T>()?;
        let replacement = MaterialUniform::from_typed(uniform.layout.clone(), parameters)?;
        self.uniform = Some(Arc::new(replacement));
        self.material_gen = next_material_gen();
        Ok(())
    }

    /// Replaces the complete semantic value set after checking IDs, types, and finite values.
    pub fn set_parameter_values(
        &mut self,
        values: MaterialParameterValues,
    ) -> Result<(), MaterialBindingError> {
        let replacement = MaterialUniform::new(self.uniform()?.layout.clone(), values)?;
        self.uniform = Some(Arc::new(replacement));
        self.material_gen = next_material_gen();
        Ok(())
    }

    /// Supplies bytes matching an authored `material_parameters` uniform.
    pub fn set_uniform_bytes(
        &mut self,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<(), MaterialBindingError> {
        if self.uniform.is_some() {
            return Err(MaterialBindingError::TypedUniform);
        }
        self.set_resource(PARAMETERS_BINDING, CustomResource::Uniform(bytes.into()))
    }

    /// Supplies read-only storage bytes at group 3 binding 1.
    pub fn set_storage_bytes(
        &mut self,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<(), MaterialBindingError> {
        let bytes = bytes.into();
        let digest = blake3::hash(&bytes);
        self.set_resource(STORAGE_BINDING, CustomResource::Storage { bytes, digest })
    }

    /// Binds a sampled 2D image to the specified custom binding in group 3.
    pub fn set_custom_texture(
        &mut self,
        binding: u32,
        texture: impl Into<TextureRef>,
    ) -> Result<(), MaterialBindingError> {
        let source = texture.into();
        self.set_resource(
            binding,
            CustomResource::Texture {
                source,
                resident: None,
            },
        )
    }

    /// Binds a sampled 2D array. All layers share dimensions, format, color space, and mip count.
    pub fn set_custom_image_array(
        &mut self,
        binding: u32,
        layers: Vec<ImageAsset>,
    ) -> Result<(), MaterialBindingError> {
        self.set_resource(binding, CustomResource::ImageArray(layers.into()))
    }

    /// Binds a non-comparison sampler to the specified custom binding in group 3.
    pub fn set_custom_sampler(
        &mut self,
        binding: u32,
        sampler: SamplerDescriptor,
    ) -> Result<(), MaterialBindingError> {
        self.set_resource(binding, CustomResource::Sampler(sampler))
    }

    /// Checks that all required authored resources have been supplied.
    pub fn validate_resources(&self) -> Result<(), MaterialBindingError> {
        self.resources
            .validate(self.resource_layout(), self.uniform.is_some())
    }

    fn set_resource(
        &mut self,
        binding: u32,
        resource: CustomResource,
    ) -> Result<(), MaterialBindingError> {
        let entry = self
            .resource_layout()
            .bindings()
            .iter()
            .find(|entry| entry.binding == binding)
            .ok_or(MaterialBindingError::UnknownBinding(binding))?;
        resource.validate(binding, entry.kind)?;
        Arc::make_mut(&mut self.resources).insert(binding, resource);
        self.material_gen = next_material_gen();
        Ok(())
    }

    /// Returns the pipeline identity, including the hook ABI and material options.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        self.shader.digest()
    }

    #[must_use]
    pub fn options(&self) -> Material3dOptions {
        self.shader.options()
    }

    #[must_use]
    pub fn resource_layout(&self) -> &Material3dResourceLayout {
        self.shader.resource_layout()
    }

    /// Identifies this component generation across shader creation and binding edits.
    #[must_use]
    pub const fn material_gen(&self) -> u64 {
        self.material_gen
    }

    /// Returns the exact optional uniform bytes. Cloning the `Arc` yields an owned key
    /// whose equality and hash use the encoded bytes, including padding and signed zero.
    #[must_use]
    pub fn uniform_data(&self) -> Option<&Arc<[u8]>> {
        if let Some(CustomResource::Uniform(bytes)) = self.resource(PARAMETERS_BINDING) {
            return Some(bytes);
        }
        self.uniform.as_ref().map(|uniform| &uniform.data)
    }

    pub(crate) fn shader(&self) -> &CompiledMaterial3d {
        &self.shader
    }

    pub(crate) fn resource(&self, binding: u32) -> Option<&CustomResource> {
        self.resources.get(binding)
    }

    pub(crate) fn resource_digest(&self) -> [u8; 32] {
        self.resources.digest()
    }

    pub(crate) fn textures(&self) -> impl Iterator<Item = &TextureRef> {
        self.resources.textures()
    }

    pub(crate) fn capture_textures(&mut self, world: &nara_ecs::World) {
        if self.resources.needs_capture() {
            let resources = Arc::make_mut(&mut self.resources);
            let previous = resources.digest();
            resources.capture_textures(world);
            if resources.digest() != previous {
                self.material_gen = next_material_gen();
            }
        }
    }

    pub(crate) fn with_resources_from(&self, source: &Self) -> Self {
        if Arc::ptr_eq(&self.shader, &source.shader) {
            return source.clone();
        }
        Self {
            shader: Arc::clone(&self.shader),
            live_shader: self.live_shader.clone(),
            uniform: source.uniform.clone(),
            resources: Arc::clone(&source.resources),
            material_gen: next_material_gen(),
        }
    }

    fn uniform(&self) -> Result<&MaterialUniform, MaterialBindingError> {
        self.uniform
            .as_deref()
            .ok_or(MaterialBindingError::MissingParameters)
    }
}

fn next_material_gen() -> u64 {
    NEXT_MATERIAL_GEN.fetch_add(1, Ordering::Relaxed)
}

fn matching_parameters(
    shader: &CompiledMaterial3d,
    reflected: &MaterialParameterLayout,
    provided: &MaterialParameterLayout,
) -> bool {
    if shader.generated_parameters() {
        reflected == provided
    } else {
        // Authored WGSL has physical fields and no stable Rust field IDs.
        reflected.byte_size() == provided.byte_size()
            && reflected.fields().len() == provided.fields().len()
            && reflected
                .fields()
                .iter()
                .zip(provided.fields())
                .all(|(a, b)| (a.name(), a.kind(), a.offset()) == (b.name(), b.kind(), b.offset()))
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
    ) -> Result<Self, MaterialBindingError> {
        let uniform = Self::new(layout, parameters.parameter_values()?)?;
        if parameters.encode_uniform()?.as_slice() != uniform.data.as_ref() {
            return Err(MaterialBindingError::ParameterEncoding);
        }
        Ok(uniform)
    }

    fn check_layout<T: MaterialParameters>(&self) -> Result<(), MaterialBindingError> {
        if T::parameter_layout()? != *self.layout {
            return Err(MaterialBindingError::ParameterLayout);
        }
        Ok(())
    }
}

/// Failure to compile a shader or bind its Rust parameters and textures.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MaterialBuildError {
    #[error(transparent)]
    Shader(#[from] ShaderCompileError),
    #[error(transparent)]
    Bindings(#[from] MaterialBindingError),
}

#[cfg(test)]
#[path = "../tests/unit/material/tests.rs"]
mod tests;
