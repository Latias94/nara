use nara_core::{Color, Vec3};

use crate::{AssetProductRef, NpakEntryKind, image::SamplerDescriptor};

use super::in_unit_interval;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum MaterialAlphaMode {
    #[default]
    Opaque,
    /// Discard fragments whose alpha is below the cutoff.
    Mask {
        cutoff: f32,
    },
    Blend,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TextureUvSet {
    #[default]
    Uv0,
    Uv1,
}

/// A sampled image product and its mesh UV stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialTexture {
    pub image: AssetProductRef,
    pub sampler: SamplerDescriptor,
    pub uv_set: TextureUvSet,
}

/// The factors and texture inputs of a metallic-roughness material.
#[derive(Debug, Clone, PartialEq)]
pub struct Material3dDescriptor {
    pub base_color: Color,
    pub metallic: f32,
    pub roughness: f32,
    /// Linear RGB emission. Values above one support high dynamic range.
    pub emissive: Vec3,
    pub normal_scale: f32,
    pub occlusion_strength: f32,
    pub alpha_mode: MaterialAlphaMode,
    pub double_sided: bool,
    pub base_color_texture: Option<MaterialTexture>,
    /// Roughness uses the green channel and metallic uses the blue channel.
    pub metallic_roughness_texture: Option<MaterialTexture>,
    pub normal_texture: Option<MaterialTexture>,
    /// Occlusion uses the red channel.
    pub occlusion_texture: Option<MaterialTexture>,
    pub emissive_texture: Option<MaterialTexture>,
}

impl Default for Material3dDescriptor {
    fn default() -> Self {
        Self {
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 1.0,
            emissive: Vec3::ZERO,
            normal_scale: 1.0,
            occlusion_strength: 1.0,
            alpha_mode: MaterialAlphaMode::Opaque,
            double_sided: false,
            base_color_texture: None,
            metallic_roughness_texture: None,
            normal_texture: None,
            occlusion_texture: None,
            emissive_texture: None,
        }
    }
}

impl Material3dDescriptor {
    pub(super) fn textures(&self) -> [Option<MaterialTexture>; 5] {
        [
            self.base_color_texture,
            self.metallic_roughness_texture,
            self.normal_texture,
            self.occlusion_texture,
            self.emissive_texture,
        ]
    }
}

/// Validated, renderer-independent material parameters and image product references.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Material3dAsset {
    descriptor: Material3dDescriptor,
}

impl Material3dAsset {
    pub fn new(descriptor: Material3dDescriptor) -> Result<Self, Material3dAssetError> {
        let Color { r, g, b, a } = descriptor.base_color;
        for (factor, valid) in [
            ("base color", [r, g, b, a].into_iter().all(in_unit_interval)),
            ("metallic", in_unit_interval(descriptor.metallic)),
            ("roughness", in_unit_interval(descriptor.roughness)),
            (
                "emissive",
                descriptor.emissive.is_finite() && descriptor.emissive.min_element() >= 0.0,
            ),
            ("normal scale", descriptor.normal_scale.is_finite()),
            (
                "occlusion strength",
                in_unit_interval(descriptor.occlusion_strength),
            ),
        ] {
            if !valid {
                return Err(Material3dAssetError::InvalidFactor(factor));
            }
        }
        if let MaterialAlphaMode::Mask { cutoff } = descriptor.alpha_mode
            && (!cutoff.is_finite() || cutoff < 0.0)
        {
            return Err(Material3dAssetError::InvalidFactor("alpha cutoff"));
        }
        Ok(Self { descriptor })
    }

    #[must_use]
    pub const fn descriptor(&self) -> &Material3dDescriptor {
        &self.descriptor
    }

    /// Visits texture product links in the order in which the descriptor defines their slots.
    pub fn dependencies(&self) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind)> {
        self.descriptor
            .textures()
            .into_iter()
            .flatten()
            .map(|texture| (texture.image, NpakEntryKind::Image))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material3dAssetError {
    #[error("invalid 3D material factor: {0}")]
    InvalidFactor(&'static str),
}
