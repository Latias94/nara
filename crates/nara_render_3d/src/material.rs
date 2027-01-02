use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nara_asset::{
    TextureRef,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_ecs::Component;
use nara_pbr_shader::CompiledMaterial3d;
#[cfg(feature = "shader-reflect")]
use nara_pbr_shader::compile_material_3d;
#[cfg(feature = "shader-wesl")]
use nara_pbr_shader::compile_material_3d_wesl;
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::WeslSource;

mod animation;
pub use animation::Material3dPropertyAnimationPlugin;
mod extension;
pub(crate) mod surface;

mod live;
mod resources;
pub use extension::MaterialExtension;
pub use live::LiveMaterialSnapshots;
use live::LiveShader;
use resources::MaterialResources;
pub use resources::{CustomResource, binding_kind_name};

pub use nara_pbr_shader::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3dBindingKind, Material3dOptions,
    Material3dResourceLayout, MaterialLayoutTier, Shader3dAsset, ShaderCompileError,
    StylizedInkMaterialPreset3d,
};
#[doc(hidden)]
pub use nara_render_core::material::__macro_support;
pub use nara_render_core::material::{
    MaterialBindingError, MaterialBindings, MaterialDeclarationError, MaterialParameterKind,
    MaterialParameterLayout, MaterialParameterValue, MaterialParameterValues, MaterialParameters,
    MaterialUniformField, Vec2, Vec3, Vec4,
};

pub const MATERIAL_BIND_GROUP: u32 = 3;
const PARAMETERS_BINDING: u32 = 0;
const STORAGE_BINDING: u32 = 1;
static NEXT_MATERIAL_GEN: AtomicU64 = AtomicU64::new(1);

/// Versioned vertex displacement, surface, coverage, and lighting hooks for a `Mesh3d`.
/// Attach alongside `StandardMaterial` to supply the stock surface inputs.
#[derive(Debug, Clone, Component)]
pub struct ShaderMaterial3d {
    shader: Arc<CompiledMaterial3d>,
    live_shader: Option<LiveShader>,
    uniform: Option<UniformParameters>,
    resources: Arc<MaterialResources>,
    material_gen: u64,
}

pub(crate) enum DescriptorResolution<T> {
    NoCustom,
    WaitingAssets,
    BindingError(MaterialBindingError),
    Ready(T),
}

impl ShaderMaterial3d {
    pub(crate) fn resolve_descriptor<T>(
        world: &nara_ecs::World,
        binding: Option<&nara_asset::model::CustomShaderBinding3d>,
        bind: impl FnOnce(
            nara_asset::Handle<Shader3dAsset>,
            &nara_asset::Assets<Shader3dAsset>,
            &nara_asset::model::CustomShaderBinding3d,
        ) -> Result<T, MaterialBindingError>,
    ) -> DescriptorResolution<T> {
        use DescriptorResolution::*;
        let Some(binding) = binding else {
            return NoCustom;
        };
        let slot = nara_asset::AssetSlot::<Shader3dAsset>::product(binding.shader);
        let Some(handle) = nara_asset::AssetResolver::resolve(world, Some(&slot)).handle else {
            return WaitingAssets;
        };
        let Some(assets) = world.get_resource::<nara_asset::Assets<Shader3dAsset>>() else {
            return WaitingAssets;
        };
        if assets.get(handle).is_none() {
            return WaitingAssets;
        }
        match bind(handle, assets, binding) {
            Ok(shader) => Ready(shader),
            Err(error) => BindingError(error),
        }
    }

    /// Resolves an NMAT candidate for inspection. A missing product remains pending.
    pub fn descriptor_candidate(
        world: &nara_ecs::World,
        binding: &nara_asset::model::CustomShaderBinding3d,
    ) -> Result<Option<Self>, MaterialBindingError> {
        match Self::resolve_descriptor(world, Some(binding), Self::from_descriptor_binding) {
            DescriptorResolution::Ready(shader) => Ok(Some(shader)),
            DescriptorResolution::BindingError(error) => Err(error),
            _ => Ok(None),
        }
    }

    /// Compiles WGSL containing vertex, surface, shadow coverage, or lighting hooks.
    /// The default tier is [`MaterialLayoutTier::FullPbr`].
    #[cfg(feature = "shader-reflect")]
    pub fn from_wgsl(source: &str) -> Result<Self, ShaderCompileError> {
        Self::from_wgsl_with_options(source, Material3dOptions::default())
    }

    /// Compiles WGSL with the specified layout tier, bounds padding, and scene color access.
    #[cfg(feature = "shader-reflect")]
    pub fn from_wgsl_with_options(
        source: &str,
        options: Material3dOptions,
    ) -> Result<Self, ShaderCompileError> {
        Ok(Self::new(compile_material_3d(source, None, options)?, None))
    }

    /// Builds a zero-extra-binding Stylized PBR-Ink material from [`StylizedInkMaterialPreset3d`].
    #[cfg(feature = "shader-reflect")]
    pub fn stylized_ink(preset: StylizedInkMaterialPreset3d) -> Result<Self, ShaderCompileError> {
        Self::stylized_ink_with_options(preset, Material3dOptions::default())
    }

    /// Builds a zero-extra-binding Stylized PBR-Ink material with custom layout options.
    #[cfg(feature = "shader-reflect")]
    pub fn stylized_ink_with_options(
        preset: StylizedInkMaterialPreset3d,
        options: Material3dOptions,
    ) -> Result<Self, ShaderCompileError> {
        Ok(Self::new(preset.compile_wgsl(options)?, None))
    }

    /// Compiles WGSL with `material_parameters` generated from [`MaterialParameters`].
    #[cfg(feature = "shader-reflect")]
    pub fn from_parameters<T: MaterialParameters>(
        source: &str,
        parameters: &T,
    ) -> Result<Self, MaterialBuildError> {
        Self::from_parameters_with_options(source, parameters, Material3dOptions::default())
    }

    /// Compiles WGSL and generates the parameter uniform for the specified material options.
    #[cfg(feature = "shader-reflect")]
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

    /// Instantiates a validated material shader. Supply any declared custom bindings before drawing.
    #[must_use]
    pub fn from_cooked(asset: &Shader3dAsset) -> Self {
        Self::new(asset.compiled().clone(), None)
    }

    /// Instantiates a cooked shader using a Rust parameter layout matching its reflected uniform.
    pub fn from_cooked_parameters<T: MaterialParameters>(
        asset: &Shader3dAsset,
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
        asset: &Shader3dAsset,
        values: MaterialParameterValues,
    ) -> Result<Self, MaterialBindingError> {
        let uniform = MaterialUniform::new(Self::cooked_layout(asset)?, values)?;
        Ok(Self::new(asset.compiled().clone(), Some(Arc::new(uniform))))
    }

    /// Resolve the NMAT parameter map once, using semantic IDs or reflected WGSL names.
    pub(crate) fn from_descriptor_binding(
        handle: nara_asset::Handle<Shader3dAsset>,
        assets: &nara_asset::Assets<Shader3dAsset>,
        binding: &nara_asset::model::CustomShaderBinding3d,
    ) -> Result<Self, MaterialBindingError> {
        use MaterialParameterValue as Value;
        use nara_asset::model::CustomShaderParamValue3d as Source;
        let asset = assets
            .get(handle)
            .ok_or(MaterialBindingError::ShaderNotResident(handle.id()))?;
        let mut material = if let Some(layout) = asset.compiled().parameter_layout() {
            let mut values = MaterialParameterValues::new();
            for (name, value) in &binding.parameters {
                let field = layout
                    .fields()
                    .iter()
                    .find(|f| f.id() == name)
                    .or_else(|| layout.fields().iter().find(|f| f.name() == name))
                    .ok_or(MaterialBindingError::ParameterLayout)?;
                let value = match *value {
                    Source::F32(x) => Value::F32(x),
                    Source::I32(x) => Value::I32(x),
                    Source::U32(x) => Value::U32(x),
                    Source::Vec2(x) => Value::Vec2(x),
                    Source::Vec3(x) => Value::Vec3(x),
                    Source::Vec4(x) => Value::Vec4(x),
                };
                if values.insert(field.id().to_owned(), value).is_some() {
                    return Err(MaterialBindingError::ParameterLayout);
                }
            }
            Self::from_live_asset_with_values(handle, assets, values)?
        } else {
            if !binding.parameters.is_empty() {
                return Err(MaterialBindingError::MissingParameters);
            }
            Self::from_live_asset(handle, assets)?
        };
        let slots = binding.textures.iter().map(|t| t.slot).collect::<Vec<_>>();
        let resolved =
            nara_pbr_shader::resolve_custom_material_textures(material.resource_layout(), &slots)
                .map_err(|_| MaterialBindingError::TextureFields)?;
        for (texture, entry) in binding.textures.iter().zip(resolved) {
            material.set_custom_texture(entry.texture_binding, texture.texture.clone())?;
            if let Some(sampler) = entry.sampler_binding {
                if let Some(CustomResource::Sampler(existing)) = material.resource(sampler)
                    && *existing != texture.sampler
                {
                    return Err(MaterialBindingError::TextureFields);
                }
                material.set_custom_sampler(sampler, texture.sampler)?;
            }
        }
        material.validate_resources()?;
        Ok(material)
    }

    fn cooked_layout(
        asset: &Shader3dAsset,
    ) -> Result<Arc<MaterialParameterLayout>, MaterialBindingError> {
        asset
            .compiled()
            .parameter_layout()
            .cloned()
            .map(Arc::new)
            .ok_or(MaterialBindingError::MissingParameters)
    }

    #[cfg(feature = "shader-reflect")]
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
            uniform: uniform.map(UniformParameters::Typed),
            resources: Arc::default(),
            material_gen: next_material_gen(),
        }
    }

    /// Returns current values keyed by their stable semantic IDs, if parameters were supplied.
    #[must_use]
    pub fn parameter_values(&self) -> Option<&MaterialParameterValues> {
        self.uniform().ok().map(|uniform| &uniform.values)
    }

    /// Reconstructs the supplied parameter layout as a typed Rust value.
    pub fn read_parameters<T: MaterialParameters>(&self) -> Result<T, MaterialBindingError> {
        let uniform = self.uniform()?;
        uniform.check_layout::<T>()?;
        Ok(T::from_parameter_values(&uniform.values)?)
    }

    /// Updates the typed values for the admitted layout. Animated values reuse the material's
    /// GPU bindings and displacement replays use the last submitted values of each view.
    pub fn set_parameters<T: MaterialParameters>(
        &mut self,
        parameters: &T,
    ) -> Result<(), MaterialBindingError> {
        let uniform = self.uniform()?;
        uniform.check_layout::<T>()?;
        let replacement = MaterialUniform::from_typed(uniform.layout.clone(), parameters)?;
        self.update_uniform(UniformParameters::Typed(Arc::new(replacement)));
        Ok(())
    }

    /// Replaces the complete semantic value set after checking IDs, types, and finite values.
    pub fn set_parameter_values(
        &mut self,
        values: MaterialParameterValues,
    ) -> Result<(), MaterialBindingError> {
        let replacement = MaterialUniform::new(self.uniform()?.layout.clone(), values)?;
        self.update_uniform(UniformParameters::Typed(Arc::new(replacement)));
        Ok(())
    }

    /// Updates the bytes of an authored group 3 binding 0 uniform in place on the GPU.
    /// The byte count and layout must match the shader's WGSL uniform layout.
    pub fn set_uniform_bytes(
        &mut self,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<(), MaterialBindingError> {
        if matches!(self.uniform, Some(UniformParameters::Typed(_))) {
            return Err(MaterialBindingError::TypedUniform);
        }
        let bytes = bytes.into();
        let expected = self
            .resource_layout()
            .uniform_size()
            .ok_or(MaterialBindingError::UnknownBinding(PARAMETERS_BINDING))?;
        check_uniform_size(expected, &bytes)?;
        self.update_uniform(UniformParameters::Raw(bytes));
        Ok(())
    }

    /// Updates an authored uniform from a plain Rust value with the matching WGSL layout.
    pub fn set_uniform<T: bytemuck::Pod>(&mut self, value: &T) -> Result<(), MaterialBindingError> {
        self.set_uniform_bytes(bytemuck::bytes_of(value))
    }

    /// Applies the same layout checks as [`Self::set_uniform`].
    pub fn with_uniform<T: bytemuck::Pod>(
        mut self,
        value: &T,
    ) -> Result<Self, MaterialBindingError> {
        self.set_uniform(value)?;
        Ok(self)
    }

    /// Binds a single custom texture at a declared group 3 binding.
    pub fn with_texture(
        mut self,
        binding: u32,
        texture: impl Into<TextureRef>,
    ) -> Result<Self, MaterialBindingError> {
        self.set_custom_texture(binding, texture)?;
        Ok(self)
    }

    fn update_uniform(&mut self, uniform: UniformParameters) {
        if self.uniform_data() != Some(uniform.data()) {
            self.uniform = Some(uniform);
            self.material_gen = next_material_gen();
        }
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
        self.validate_bindings(self.resource_layout())
    }

    fn validate_bindings(
        &self,
        layout: &Material3dResourceLayout,
    ) -> Result<(), MaterialBindingError> {
        if let Some(expected) = layout.uniform_size() {
            let bytes = self.uniform_data().ok_or(MaterialBindingError::Missing {
                binding: PARAMETERS_BINDING,
                kind: "material_parameters",
            })?;
            check_uniform_size(expected, bytes)?;
        }
        self.resources.validate(layout)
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

    /// Returns the exact optional uniform bytes. Clone the `Arc` to retain a value snapshot.
    #[must_use]
    pub fn uniform_data(&self) -> Option<&Arc<[u8]>> {
        self.uniform.as_ref().map(UniformParameters::data)
    }

    pub fn shader(&self) -> &CompiledMaterial3d {
        &self.shader
    }

    pub fn resource(&self, binding: u32) -> Option<&CustomResource> {
        self.resources.get(binding)
    }

    pub fn resource_digest(&self) -> [u8; 32] {
        self.resources.digest()
    }

    pub fn textures(&self) -> impl Iterator<Item = &TextureRef> {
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

    /// Uses the source bindings and uniform with this material's shader.
    /// Bindings transferred across shaders must satisfy this shader's layout.
    pub fn with_resources_from(&self, source: &Self) -> Result<Self, MaterialBindingError> {
        if Arc::ptr_eq(&self.shader, &source.shader) {
            return Ok(source.clone());
        }
        let layout = self.resource_layout();
        match &source.uniform {
            Some(UniformParameters::Typed(uniform)) => {
                self.validate_parameter_layout(&uniform.layout)?;
            }
            Some(UniformParameters::Raw(_)) if layout.uniform_size().is_none() => {
                return Err(MaterialBindingError::UnknownBinding(PARAMETERS_BINDING));
            }
            _ => {}
        }
        source.validate_bindings(layout)?;
        Ok(Self {
            shader: Arc::clone(&self.shader),
            live_shader: self.live_shader.clone(),
            uniform: source.uniform.clone(),
            resources: Arc::clone(&source.resources),
            material_gen: next_material_gen(),
        })
    }

    fn validate_parameter_layout(
        &self,
        provided: &MaterialParameterLayout,
    ) -> Result<(), MaterialBindingError> {
        if !self
            .shader
            .parameter_layout()
            .is_some_and(|reflected| matching_parameters(&self.shader, reflected, provided))
        {
            return Err(MaterialBindingError::ParameterLayout);
        }
        Ok(())
    }

    fn uniform(&self) -> Result<&MaterialUniform, MaterialBindingError> {
        match &self.uniform {
            Some(UniformParameters::Typed(uniform)) => Ok(uniform),
            _ => Err(MaterialBindingError::MissingParameters),
        }
    }
}

fn check_uniform_size(expected: u64, bytes: &[u8]) -> Result<(), MaterialBindingError> {
    let actual = bytes.len() as u64;
    if expected != actual {
        return Err(MaterialBindingError::UniformSize { expected, actual });
    }
    Ok(())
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

#[derive(Debug, Clone)]
enum UniformParameters {
    Typed(Arc<MaterialUniform>),
    Raw(Arc<[u8]>),
}

impl UniformParameters {
    fn data(&self) -> &Arc<[u8]> {
        match self {
            Self::Typed(uniform) => &uniform.data,
            Self::Raw(bytes) => bytes,
        }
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
