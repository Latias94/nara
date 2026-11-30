use nara_core::{Color, Vec2, Vec3};

use crate::{AssetProductRef, NpakEntryKind, image::SamplerDescriptor};

use super::in_unit_interval;

/// The lighting model authored for a 3D material.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ShadingModel3d {
    #[default]
    Pbr,
    Unlit,
}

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

/// Scales a mesh UV, rotates it about the origin, then adds the offset.
///
/// The origin is at the top left, with `+U` to the right and `+V` down. A positive
/// rotation in radians rotates counterclockwise in that space. For scale `(sx, sy)`,
/// rotation `r`, and offset `(ox, oy)`, the mapping is
///
/// ```text
/// u' = cos(r) * sx * u + sin(r) * sy * v + ox
/// v' = -sin(r) * sx * u + cos(r) * sy * v + oy
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UvTransform2d {
    pub offset: Vec2,
    pub scale: Vec2,
    pub rotation: f32,
}

impl UvTransform2d {
    pub const IDENTITY: Self = Self {
        offset: Vec2::ZERO,
        scale: Vec2::ONE,
        rotation: 0.0,
    };

    /// Applies the top-left UV mapping to one coordinate.
    #[must_use]
    pub fn apply(self, uv: Vec2) -> Vec2 {
        let scaled = self.scale * uv;
        let (sin, cos) = self.rotation.sin_cos();
        Vec2::new(
            cos * scaled.x + sin * scaled.y,
            -sin * scaled.x + cos * scaled.y,
        ) + self.offset
    }

    fn is_finite(self) -> bool {
        self.offset.is_finite() && self.scale.is_finite() && self.rotation.is_finite()
    }
}

impl Default for UvTransform2d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// A sampled image product and its mesh UV mapping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaterialTexture {
    pub image: AssetProductRef,
    pub sampler: SamplerDescriptor,
    /// The effective mesh UV stream, including any authored UV set override.
    pub uv_set: TextureUvSet,
    pub uv_transform: UvTransform2d,
}

/// The shading model, factors, and texture inputs of a 3D material.
#[derive(Debug, Clone, PartialEq)]
pub struct Material3dDescriptor {
    pub shading_model: ShadingModel3d,
    pub base_color: Color,
    pub metallic: f32,
    pub roughness: f32,
    /// Linear RGB emission. Values above one support high dynamic range.
    pub emissive: Vec3,
    pub normal_scale: f32,
    pub occlusion_strength: f32,
    pub alpha_mode: MaterialAlphaMode,
    pub double_sided: bool,
    pub clearcoat_factor: f32,
    pub clearcoat_roughness: f32,
    pub clearcoat_normal_scale: f32,
    /// Linear RGB color of the sheen layer.
    pub sheen_color: Vec3,
    pub sheen_roughness: f32,
    pub base_color_texture: Option<MaterialTexture>,
    /// Roughness uses the green channel and metallic uses the blue channel.
    pub metallic_roughness_texture: Option<MaterialTexture>,
    pub normal_texture: Option<MaterialTexture>,
    /// Occlusion uses the red channel.
    pub occlusion_texture: Option<MaterialTexture>,
    pub emissive_texture: Option<MaterialTexture>,
    /// Clearcoat intensity uses the red channel.
    pub clearcoat_texture: Option<MaterialTexture>,
    /// Clearcoat roughness uses the green channel.
    pub clearcoat_roughness_texture: Option<MaterialTexture>,
    pub clearcoat_normal_texture: Option<MaterialTexture>,
    /// Sheen color uses sRGB from the red, green, and blue channels.
    pub sheen_color_texture: Option<MaterialTexture>,
    /// Sheen roughness uses the alpha channel.
    pub sheen_roughness_texture: Option<MaterialTexture>,
}

impl Default for Material3dDescriptor {
    fn default() -> Self {
        Self {
            shading_model: ShadingModel3d::Pbr,
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 1.0,
            emissive: Vec3::ZERO,
            normal_scale: 1.0,
            occlusion_strength: 1.0,
            alpha_mode: MaterialAlphaMode::Opaque,
            double_sided: false,
            clearcoat_factor: 0.0,
            clearcoat_roughness: 0.0,
            clearcoat_normal_scale: 1.0,
            sheen_color: Vec3::ZERO,
            sheen_roughness: 0.0,
            base_color_texture: None,
            metallic_roughness_texture: None,
            normal_texture: None,
            occlusion_texture: None,
            emissive_texture: None,
            clearcoat_texture: None,
            clearcoat_roughness_texture: None,
            clearcoat_normal_texture: None,
            sheen_color_texture: None,
            sheen_roughness_texture: None,
        }
    }
}

impl Material3dDescriptor {
    pub(super) fn texture_slots(&self) -> [(&'static str, Option<&MaterialTexture>); 10] {
        [
            ("base color", self.base_color_texture.as_ref()),
            (
                "metallic roughness",
                self.metallic_roughness_texture.as_ref(),
            ),
            ("normal", self.normal_texture.as_ref()),
            ("occlusion", self.occlusion_texture.as_ref()),
            ("emissive", self.emissive_texture.as_ref()),
            ("clearcoat", self.clearcoat_texture.as_ref()),
            (
                "clearcoat roughness",
                self.clearcoat_roughness_texture.as_ref(),
            ),
            ("clearcoat normal", self.clearcoat_normal_texture.as_ref()),
            ("sheen color", self.sheen_color_texture.as_ref()),
            ("sheen roughness", self.sheen_roughness_texture.as_ref()),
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
            (
                "clearcoat factor",
                in_unit_interval(descriptor.clearcoat_factor),
            ),
            (
                "clearcoat roughness",
                in_unit_interval(descriptor.clearcoat_roughness),
            ),
            (
                "clearcoat normal scale",
                descriptor.clearcoat_normal_scale.is_finite(),
            ),
            (
                "sheen color",
                descriptor
                    .sheen_color
                    .to_array()
                    .into_iter()
                    .all(in_unit_interval),
            ),
            (
                "sheen roughness",
                in_unit_interval(descriptor.sheen_roughness),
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
        for (slot, texture) in descriptor.texture_slots() {
            if let Some(texture) = texture
                && !texture.uv_transform.is_finite()
            {
                return Err(Material3dAssetError::InvalidUvTransform { slot });
            }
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
            .texture_slots()
            .into_iter()
            .filter_map(|(_, texture)| texture)
            .map(|texture| (texture.image, NpakEntryKind::Image))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material3dAssetError {
    #[error("invalid 3D material factor: {0}")]
    InvalidFactor(&'static str),
    #[error("3D material texture slot '{slot}' has a nonfinite UV transform")]
    InvalidUvTransform { slot: &'static str },
}
