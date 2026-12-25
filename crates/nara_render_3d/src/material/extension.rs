#[cfg(feature = "shader-reflect")]
use std::fmt::Write as _;

#[cfg(feature = "shader-reflect")]
use nara_asset::image::SamplerDescriptor;
use nara_ecs::Bundle;
#[cfg(feature = "shader-reflect")]
use nara_render_core::material::{validate_id, validate_name};

use super::ShaderMaterial3d;
#[cfg(feature = "shader-reflect")]
use super::{Material3dOptions, MaterialBindingError, MaterialBindings, MaterialBuildError};
use nara_render_data_3d::StandardMaterial;

#[cfg(feature = "shader-reflect")]
const FIRST_TEXTURE_BINDING: u32 = 4;

/// A stock surface and its custom vertex, surface or lighting hooks.
#[derive(Bundle)]
pub struct MaterialExtension {
    pub base: StandardMaterial,
    pub extension: ShaderMaterial3d,
}

#[cfg(feature = "shader-reflect")]
impl MaterialExtension {
    /// Composes a stock surface with WGSL hooks backed by derived material bindings.
    /// Each texture is available by its Rust field name with a matching `<name>_sampler`.
    pub fn try_new<B: MaterialBindings>(
        base: StandardMaterial,
        source: &str,
        bindings: &B,
        options: Material3dOptions,
    ) -> Result<Self, MaterialBuildError> {
        Ok(Self {
            base,
            extension: ShaderMaterial3d::try_from_bindings(source, bindings, options)?,
        })
    }
}

#[cfg(feature = "shader-reflect")]
impl ShaderMaterial3d {
    /// Compiles WGSL and binds the derived uniform and sampled textures.
    /// Texture samplers use linear filtering and clamp at the image edges.
    pub fn try_from_bindings<B: MaterialBindings>(
        source: &str,
        bindings: &B,
        options: Material3dOptions,
    ) -> Result<Self, MaterialBuildError> {
        let textures = bindings.textures();
        if textures.len() != B::TEXTURES.len() || textures.len() > 16 {
            return Err(MaterialBindingError::TextureFields.into());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut wgsl = String::from(source);
        for (index, field) in B::TEXTURES.iter().enumerate() {
            validate_id(field.id, "texture").map_err(MaterialBindingError::from)?;
            validate_name(field.name, "texture").map_err(MaterialBindingError::from)?;
            if !ids.insert(field.id) {
                return Err(MaterialBindingError::TextureFields.into());
            }
            let texture = FIRST_TEXTURE_BINDING + index as u32 * 2;
            let sampler = texture + 1;
            let name = field.name;
            write!(wgsl, "\n@group(3) @binding({texture}) var {name}: texture_2d<f32>;\n@group(3) @binding({sampler}) var {name}_sampler: sampler;\n")
                .expect("writing to a String");
        }
        let mut material =
            Self::from_parameters_with_options(&wgsl, bindings.parameters(), options)?;
        for (index, texture) in textures.into_iter().enumerate() {
            let slot = FIRST_TEXTURE_BINDING + index as u32 * 2;
            material.set_custom_texture(slot, texture)?;
            material.set_custom_sampler(slot + 1, SamplerDescriptor::LINEAR_CLAMP)?;
        }
        material.validate_resources()?;
        Ok(material)
    }
}
