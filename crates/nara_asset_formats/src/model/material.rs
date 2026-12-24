use nara_core::{Color, LinearRgb, Vec2};

use crate::{AlphaMode, AssetProductRef, NpakEntryKind, TextureRef, image::SamplerDescriptor};

use super::in_unit_interval;

/// The lighting model authored for a 3D material.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum ShadingModel3d {
    #[default]
    Pbr,
    Unlit,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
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
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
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

/// A texture binding and its sampling parameters for a mesh UV stream.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct TextureBinding3d {
    #[cfg_attr(feature = "authoring", serde(deserialize_with = "image_product"))]
    pub texture: TextureRef,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub sampler: SamplerDescriptor,
    /// The effective mesh UV stream, including any authored UV set override.
    #[cfg_attr(feature = "authoring", serde(default))]
    pub uv_set: TextureUvSet,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub uv_transform: UvTransform2d,
}

#[cfg(feature = "authoring")]
fn image_product<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<TextureRef, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(TextureRef::product)
}

impl From<TextureRef> for TextureBinding3d {
    fn from(texture: TextureRef) -> Self {
        Self {
            texture,
            sampler: SamplerDescriptor::default(),
            uv_set: TextureUvSet::default(),
            uv_transform: UvTransform2d::IDENTITY,
        }
    }
}

impl From<TextureRef> for Option<TextureBinding3d> {
    fn from(texture: TextureRef) -> Self {
        Some(texture.into())
    }
}

/// The shading model, factors, and texture inputs of a 3D material.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct Material3dDescriptor {
    pub shading_model: ShadingModel3d,
    pub base_color: Color,
    pub metallic: f32,
    pub roughness: f32,
    /// Linear RGB emission. Values above one support high dynamic range.
    pub emissive: LinearRgb,
    pub normal_scale: f32,
    pub occlusion_strength: f32,
    pub alpha_mode: AlphaMode,
    pub double_sided: bool,
    pub clearcoat_factor: f32,
    pub clearcoat_roughness: f32,
    pub clearcoat_normal_scale: f32,
    /// Linear RGB color of the sheen layer.
    pub sheen_color: LinearRgb,
    pub sheen_roughness: f32,
    pub transmission_factor: f32,
    pub ior: f32,
    /// Thickness of the transmitting medium in local mesh units.
    pub thickness_factor: f32,
    /// Distance in world units for light to reach `attenuation_color`. Infinity disables absorption.
    pub attenuation_distance: f32,
    pub attenuation_color: LinearRgb,
    pub subsurface_factor: f32,
    pub subsurface_color: LinearRgb,
    pub subsurface_radius: f32,
    pub anisotropy_strength: f32,
    /// Rotation in radians around the surface normal.
    pub anisotropy_rotation: f32,
    pub height_scale: f32,
    pub use_vertex_colors: bool,
    /// Uses sharp pixel-art bilinear filtering (`fwidth`-clamped texel transitions) on color maps.
    pub sharp_bilinear: bool,
    pub base_color_texture: Option<TextureBinding3d>,
    /// Roughness uses the green channel and metallic uses the blue channel.
    pub metallic_roughness_texture: Option<TextureBinding3d>,
    pub normal_texture: Option<TextureBinding3d>,
    /// Occlusion uses the red channel.
    pub occlusion_texture: Option<TextureBinding3d>,
    pub emissive_texture: Option<TextureBinding3d>,
    /// Clearcoat intensity uses the red channel.
    pub clearcoat_texture: Option<TextureBinding3d>,
    /// Clearcoat roughness uses the green channel.
    pub clearcoat_roughness_texture: Option<TextureBinding3d>,
    pub clearcoat_normal_texture: Option<TextureBinding3d>,
    /// Sheen color uses sRGB from the red, green, and blue channels.
    pub sheen_color_texture: Option<TextureBinding3d>,
    /// Sheen roughness uses the alpha channel.
    pub sheen_roughness_texture: Option<TextureBinding3d>,
    /// Transmission uses the red channel.
    pub transmission_texture: Option<TextureBinding3d>,
    /// Thickness uses the green channel.
    pub thickness_texture: Option<TextureBinding3d>,
    pub subsurface_texture: Option<TextureBinding3d>,
    /// Anisotropy uses red and green for direction and blue for strength.
    pub anisotropy_texture: Option<TextureBinding3d>,
    /// Height uses the red channel.
    pub height_texture: Option<TextureBinding3d>,
}

impl Default for Material3dDescriptor {
    fn default() -> Self {
        Self {
            shading_model: ShadingModel3d::Pbr,
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 1.0,
            emissive: LinearRgb::BLACK,
            normal_scale: 1.0,
            occlusion_strength: 1.0,
            alpha_mode: AlphaMode::Opaque,
            double_sided: false,
            clearcoat_factor: 0.0,
            clearcoat_roughness: 0.0,
            clearcoat_normal_scale: 1.0,
            sheen_color: LinearRgb::BLACK,
            sheen_roughness: 0.0,
            transmission_factor: 0.0,
            ior: 1.5,
            thickness_factor: 0.0,
            attenuation_distance: f32::INFINITY,
            attenuation_color: LinearRgb::WHITE,
            subsurface_factor: 0.0,
            subsurface_color: LinearRgb::WHITE,
            subsurface_radius: 0.0,
            anisotropy_strength: 0.0,
            anisotropy_rotation: 0.0,
            height_scale: 0.0,
            use_vertex_colors: false,
            sharp_bilinear: false,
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
            transmission_texture: None,
            thickness_texture: None,
            subsurface_texture: None,
            anisotropy_texture: None,
            height_texture: None,
        }
    }
}

impl Material3dDescriptor {
    /// The named texture slots in NMAT order, including absent bindings.
    #[must_use]
    pub fn texture_slots(&self) -> [(&'static str, Option<&TextureBinding3d>); 15] {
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
            ("transmission", self.transmission_texture.as_ref()),
            ("thickness", self.thickness_texture.as_ref()),
            ("subsurface", self.subsurface_texture.as_ref()),
            ("anisotropy", self.anisotropy_texture.as_ref()),
            ("height", self.height_texture.as_ref()),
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
                descriptor.emissive.is_finite()
                    && descriptor.emissive.to_vec3().min_element() >= 0.0,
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
            (
                "transmission factor",
                in_unit_interval(descriptor.transmission_factor),
            ),
            (
                "index of refraction",
                descriptor.ior == 0.0 || descriptor.ior.is_finite() && descriptor.ior >= 1.0,
            ),
            (
                "thickness factor",
                descriptor.thickness_factor.is_finite() && descriptor.thickness_factor >= 0.0,
            ),
            (
                "attenuation distance",
                !descriptor.attenuation_distance.is_nan() && descriptor.attenuation_distance > 0.0,
            ),
            (
                "attenuation color",
                descriptor
                    .attenuation_color
                    .to_array()
                    .into_iter()
                    .all(in_unit_interval),
            ),
            (
                "subsurface factor",
                in_unit_interval(descriptor.subsurface_factor),
            ),
            (
                "subsurface color",
                descriptor
                    .subsurface_color
                    .to_array()
                    .into_iter()
                    .all(in_unit_interval),
            ),
            (
                "subsurface radius",
                descriptor.subsurface_radius.is_finite() && descriptor.subsurface_radius >= 0.0,
            ),
            (
                "anisotropy strength",
                in_unit_interval(descriptor.anisotropy_strength),
            ),
            (
                "anisotropy rotation",
                descriptor.anisotropy_rotation.is_finite(),
            ),
            (
                "height scale",
                descriptor.height_scale.is_finite() && descriptor.height_scale >= 0.0,
            ),
        ] {
            if !valid {
                return Err(Material3dAssetError::InvalidFactor(factor));
            }
        }
        if let AlphaMode::Mask { cutoff } = descriptor.alpha_mode
            && (!cutoff.is_finite() || cutoff < 0.0)
        {
            return Err(Material3dAssetError::InvalidFactor("alpha cutoff"));
        }
        for (index, (slot, texture)) in descriptor.texture_slots().into_iter().enumerate() {
            let Some(texture) = texture else { continue };
            if !texture.uv_transform.is_finite() {
                return Err(Material3dAssetError::InvalidUvTransform { slot });
            }
            // These slots are packed from image mip chains into the scalar atlas.
            if matches!(index, 5 | 6 | 9..=14) && texture.texture.target().is_some() {
                return Err(Material3dAssetError::ScalarAtlasRenderTarget { slot });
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
            .filter_map(|(_, binding)| binding?.texture.product_ref())
            .map(|product| (product, NpakEntryKind::Image))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material3dAssetError {
    #[error("material descriptor edits require an inline material")]
    ReferencedMaterial,
    #[error("cannot clone an unresolved 3D material into an inline slot")]
    UnresolvedMaterial,
    #[error("invalid 3D material factor: {0}")]
    InvalidFactor(&'static str),
    #[error("3D material texture slot '{slot}' has a nonfinite UV transform")]
    InvalidUvTransform { slot: &'static str },
    #[error("3D material texture slot '{slot}' requires an image for the scalar atlas")]
    ScalarAtlasRenderTarget { slot: &'static str },
}
