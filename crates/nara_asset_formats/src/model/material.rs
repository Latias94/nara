use nara_core::{Color, LinearRgb, Vec2};

use crate::{AlphaMode, AssetProductRef, NpakEntryKind, TextureRef, image::SamplerDescriptor};

use super::in_unit_interval;

/// Minimum valid VRM 1.0 MToon render queue offset.
pub const MTOON_RENDER_QUEUE_OFFSET_MIN: i8 = -9;
/// Maximum valid VRM 1.0 MToon render queue offset.
pub const MTOON_RENDER_QUEUE_OFFSET_MAX: i8 = 9;

/// The lighting model authored for a 3D material.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum ShadingModel3d {
    #[default]
    Pbr,
    Unlit,
    /// Native VRM 1.0 `VRMC_materials_mtoon` cel/toon shading.
    MToon,
}

/// Coordinate space in which an MToon inverted-hull outline width is evaluated.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum MToonOutlineWidthMode {
    #[default]
    None,
    /// Outline width is measured in world-space meters.
    WorldCoordinates,
    /// Outline width is measured relative to screen height.
    ScreenCoordinates,
}

/// Native VRM 1.0 (`VRMC_materials_mtoon`) factors and texture bindings.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct MToonDescriptor {
    /// Linear RGB color of the shaded band (`shadeColorFactor`).
    pub shade_color: LinearRgb,
    /// Signed terminator shift (`shadingShiftFactor`).
    pub shading_shift: f32,
    /// Multiplier for `shading_shift_texture` red channel (`shadingShiftTexture.scale`).
    pub shading_shift_scale: f32,
    /// Band sharpness in `[0, 1]` (`shadingToonyFactor`).
    pub shading_toony: f32,
    /// Global illumination equalization factor in `[0, 1]` (`giEqualizationFactor`).
    pub gi_equalization: f32,
    /// Linear RGB multiplier for the view-space MatCap texture (`matcapFactor`).
    pub matcap_color: LinearRgb,
    /// Linear RGB color of the parametric Fresnel rim (`parametricRimColorFactor`).
    pub parametric_rim_color: LinearRgb,
    /// Nonnegative Fresnel exponent for parametric rim (`parametricRimFresnelPowerFactor`).
    pub parametric_rim_fresnel_power: f32,
    /// Signed offset applied before Fresnel exponentiation (`parametricRimLiftFactor`).
    pub parametric_rim_lift: f32,
    /// Fraction of scene lighting mixed into rim lighting in `[0, 1]` (`rimLightingMixFactor`).
    pub rim_lighting_mix: f32,
    /// Coordinate space for inverted-hull outline extrusion (`outlineWidthMode`).
    pub outline_width_mode: MToonOutlineWidthMode,
    /// Nonnegative outline width (`outlineWidthFactor`).
    pub outline_width_factor: f32,
    /// Linear RGB color of the outline (`outlineColorFactor`).
    pub outline_color: LinearRgb,
    /// Fraction of scene lighting mixed into the outline color in `[0, 1]` (`outlineLightingMixFactor`).
    pub outline_lighting_mix: f32,
    /// Horizontal UV animation scroll speed in cycles per second.
    pub uv_animation_scroll_x_speed: f32,
    /// Vertical UV animation scroll speed in cycles per second.
    pub uv_animation_scroll_y_speed: f32,
    /// UV animation rotation speed in radians per second around `(0.5, 0.5)`.
    pub uv_animation_rotation_speed: f32,
    /// Whether blended surfaces write depth (`transparentWithZWrite`).
    pub transparent_with_z_write: bool,
    /// Signed transparent render-queue offset clamped to `-9..=+9` (`renderQueueOffsetNumber`).
    pub render_queue_offset: i8,
    /// RGB multiplier for `shade_color` (`shadeMultiplyTexture`).
    pub shade_color_texture: Option<TextureBinding3d>,
    /// Red-channel additive terminator shift (`shadingShiftTexture`).
    pub shading_shift_texture: Option<TextureBinding3d>,
    /// Sphere-mapped view-space reflection map (`matcapTexture`).
    pub matcap_texture: Option<TextureBinding3d>,
    /// RGB multiplier for parametric rim + MatCap (`rimMultiplyTexture`).
    pub rim_texture: Option<TextureBinding3d>,
    /// Green-channel multiplier for vertex-stage outline extrusion (`outlineWidthMultiplyTexture`).
    pub outline_width_texture: Option<TextureBinding3d>,
    /// Blue-channel mask scaling UV animation speed (`uvAnimationMaskTexture`).
    pub uv_animation_mask_texture: Option<TextureBinding3d>,
}

impl Default for MToonDescriptor {
    fn default() -> Self {
        Self {
            shade_color: LinearRgb::WHITE,
            shading_shift: 0.0,
            shading_shift_scale: 1.0,
            shading_toony: 0.9,
            gi_equalization: 0.9,
            matcap_color: LinearRgb::WHITE,
            parametric_rim_color: LinearRgb::BLACK,
            parametric_rim_fresnel_power: 5.0,
            parametric_rim_lift: 0.0,
            rim_lighting_mix: 1.0,
            outline_width_mode: MToonOutlineWidthMode::None,
            outline_width_factor: 0.0,
            outline_color: LinearRgb::BLACK,
            outline_lighting_mix: 1.0,
            uv_animation_scroll_x_speed: 0.0,
            uv_animation_scroll_y_speed: 0.0,
            uv_animation_rotation_speed: 0.0,
            transparent_with_z_write: false,
            render_queue_offset: 0,
            shade_color_texture: None,
            shading_shift_texture: None,
            matcap_texture: None,
            rim_texture: None,
            outline_width_texture: None,
            uv_animation_mask_texture: None,
        }
    }
}

impl MToonDescriptor {
    /// Returns [`Self::render_queue_offset`] clamped to `-9..=+9`.
    #[must_use]
    pub const fn clamped_render_queue_offset(&self) -> i8 {
        if self.render_queue_offset < MTOON_RENDER_QUEUE_OFFSET_MIN {
            MTOON_RENDER_QUEUE_OFFSET_MIN
        } else if self.render_queue_offset > MTOON_RENDER_QUEUE_OFFSET_MAX {
            MTOON_RENDER_QUEUE_OFFSET_MAX
        } else {
            self.render_queue_offset
        }
    }

    /// The six named MToon texture slots in NMAT wire order, including absent bindings.
    #[must_use]
    pub fn texture_slots(&self) -> [(&'static str, Option<&TextureBinding3d>); 6] {
        [
            ("shade color", self.shade_color_texture.as_ref()),
            ("shading shift", self.shading_shift_texture.as_ref()),
            ("matcap", self.matcap_texture.as_ref()),
            ("rim", self.rim_texture.as_ref()),
            ("outline width", self.outline_width_texture.as_ref()),
            ("uv animation mask", self.uv_animation_mask_texture.as_ref()),
        ]
    }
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

/// Numeric WGSL parameter types accepted by the material uniform layout.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum CustomShaderParamValue3d {
    F32(f32),
    I32(i32),
    U32(u32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec4([f32; 4]),
}
impl CustomShaderParamValue3d {
    fn is_finite(self) -> bool {
        match self {
            Self::F32(x) => x.is_finite(),
            Self::I32(_) | Self::U32(_) => true,
            Self::Vec2(v) => v.into_iter().all(f32::is_finite),
            Self::Vec3(v) => v.into_iter().all(f32::is_finite),
            Self::Vec4(v) => v.into_iter().all(f32::is_finite),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct CustomShaderTexture3d {
    pub slot: u32,
    #[cfg_attr(feature = "authoring", serde(deserialize_with = "image_product"))]
    pub texture: TextureRef,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub sampler: SamplerDescriptor,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct CustomShaderBinding3d {
    pub shader: AssetProductRef,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub parameters: std::collections::BTreeMap<String, CustomShaderParamValue3d>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub textures: Vec<CustomShaderTexture3d>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub interface_digest: Option<[u8; 32]>,
}

impl CustomShaderBinding3d {
    pub const MAX_PARAMETERS: usize = 32;
    pub const MAX_TEXTURES: usize = 16;
    fn validate(&self) -> Result<(), Material3dAssetError> {
        if self.parameters.len() > Self::MAX_PARAMETERS || self.textures.len() > Self::MAX_TEXTURES
        {
            return Err(Material3dAssetError::InvalidFactor(
                "custom shader binding count",
            ));
        }
        for (name, value) in &self.parameters {
            if name.trim().is_empty() || name.len() > 255 || !value.is_finite() {
                return Err(Material3dAssetError::InvalidFactor(
                    "custom shader parameter",
                ));
            }
        }
        for (i, t) in self.textures.iter().enumerate() {
            if self.textures[..i].iter().any(|other| other.slot == t.slot) {
                return Err(Material3dAssetError::InvalidFactor(
                    "duplicate custom shader texture slot",
                ));
            }
        }
        Ok(())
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
    /// Multiply indirect lighting by vertex alpha and exclude it from coverage.
    pub vertex_alpha_as_ao: bool,
    /// Multiply indirect lighting by the instance's custom X channel.
    pub instance_custom_x_as_ao: bool,
    /// Uses sharp pixel-art bilinear filtering (`fwidth`-clamped texel transitions) on color maps.
    pub sharp_bilinear: bool,
    /// Multiplier in `[0, 1]` applied during bloom highlight extraction (`0.0` exempts from bloom,
    /// `1.0` uses full physical bloom).
    pub bloom_contribution: f32,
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
    /// Optional native VRM 1.0 MToon parameters and texture bindings (`shading_model == MToon`).
    pub mtoon: Option<Box<MToonDescriptor>>,
    #[cfg_attr(
        feature = "authoring",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub custom_shader: Option<Box<CustomShaderBinding3d>>,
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
            vertex_alpha_as_ao: false,
            instance_custom_x_as_ao: false,
            sharp_bilinear: false,
            bloom_contribution: 1.0,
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
            mtoon: None,
            custom_shader: None,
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

    /// Visits all bound textures that sample mesh UV coordinates (`TEXCOORD_0` / `TEXCOORD_1`),
    /// covering the 15 base slots plus MToon's 5 mesh-UV maps while excluding view-space MatCap.
    pub fn mesh_uv_texture_bindings(
        &self,
    ) -> impl Iterator<Item = (&'static str, &TextureBinding3d)> {
        let base = self
            .texture_slots()
            .into_iter()
            .filter_map(|(slot, binding)| binding.map(|binding| (slot, binding)));
        let mtoon = self
            .mtoon
            .as_deref()
            .into_iter()
            .flat_map(|mtoon| {
                [
                    ("shade color", mtoon.shade_color_texture.as_ref()),
                    ("shading shift", mtoon.shading_shift_texture.as_ref()),
                    ("rim", mtoon.rim_texture.as_ref()),
                    ("outline width", mtoon.outline_width_texture.as_ref()),
                    (
                        "uv animation mask",
                        mtoon.uv_animation_mask_texture.as_ref(),
                    ),
                ]
            })
            .filter_map(|(slot, binding)| binding.map(|binding| (slot, binding)));
        base.chain(mtoon)
    }

    /// Reports `(needs_uv0, needs_uv1)` across all mesh-UV texture bindings on this material.
    #[must_use]
    pub fn required_uv_sets(&self) -> (bool, bool) {
        let mut needs_uv0 = false;
        let mut needs_uv1 = false;
        for (_, binding) in self.mesh_uv_texture_bindings() {
            match binding.uv_set {
                TextureUvSet::Uv0 => needs_uv0 = true,
                TextureUvSet::Uv1 => needs_uv1 = true,
            }
        }
        (needs_uv0, needs_uv1)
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
            (
                "bloom contribution",
                in_unit_interval(descriptor.bloom_contribution),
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
        if descriptor.shading_model != ShadingModel3d::MToon && descriptor.mtoon.is_some() {
            return Err(Material3dAssetError::InvalidFactor("mtoon descriptor"));
        }
        if let Some(mtoon) = descriptor.mtoon.as_deref() {
            validate_mtoon(mtoon)?;
        }
        if let Some(shader) = descriptor.custom_shader.as_deref() {
            shader.validate()?;
        }
        Ok(Self { descriptor })
    }

    #[must_use]
    pub const fn descriptor(&self) -> &Material3dDescriptor {
        &self.descriptor
    }

    /// Includes inline and handle-backed images for runtime residency tracking.
    pub fn textures(&self) -> impl Iterator<Item = &TextureRef> {
        let base = self
            .descriptor
            .texture_slots()
            .into_iter()
            .filter_map(|(_, binding)| Some(&binding?.texture));
        let mtoon = self
            .descriptor
            .mtoon
            .as_deref()
            .into_iter()
            .flat_map(MToonDescriptor::texture_slots)
            .filter_map(|(_, binding)| Some(&binding?.texture));
        let custom = self
            .descriptor
            .custom_shader
            .iter()
            .flat_map(|binding| binding.textures.iter().map(|t| &t.texture));
        base.chain(mtoon).chain(custom)
    }
    pub fn image_dependencies(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.textures().filter_map(TextureRef::product_ref)
    }
    pub fn custom_shader(&self) -> Option<AssetProductRef> {
        self.descriptor.custom_shader.as_ref().map(|b| b.shader)
    }
    pub fn dependencies(&self) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind)> + '_ {
        self.image_dependencies()
            .map(|p| (p, NpakEntryKind::Image))
            .chain(self.custom_shader().map(|p| (p, NpakEntryKind::Shader3d)))
    }
}

fn validate_mtoon(mtoon: &MToonDescriptor) -> Result<(), Material3dAssetError> {
    let nonnegative_color =
        |color: LinearRgb| color.is_finite() && color.to_vec3().min_element() >= 0.0;
    for (factor, valid) in [
        ("mtoon shade color", nonnegative_color(mtoon.shade_color)),
        ("mtoon shading shift", mtoon.shading_shift.is_finite()),
        (
            "mtoon shading shift scale",
            mtoon.shading_shift_scale.is_finite(),
        ),
        ("mtoon shading toony", in_unit_interval(mtoon.shading_toony)),
        (
            "mtoon gi equalization",
            in_unit_interval(mtoon.gi_equalization),
        ),
        ("mtoon matcap color", nonnegative_color(mtoon.matcap_color)),
        (
            "mtoon parametric rim color",
            nonnegative_color(mtoon.parametric_rim_color),
        ),
        (
            "mtoon parametric rim fresnel power",
            mtoon.parametric_rim_fresnel_power.is_finite()
                && mtoon.parametric_rim_fresnel_power >= 0.0,
        ),
        (
            "mtoon parametric rim lift",
            mtoon.parametric_rim_lift.is_finite(),
        ),
        (
            "mtoon rim lighting mix",
            in_unit_interval(mtoon.rim_lighting_mix),
        ),
        (
            "mtoon outline width factor",
            mtoon.outline_width_factor.is_finite() && mtoon.outline_width_factor >= 0.0,
        ),
        (
            "mtoon outline color",
            nonnegative_color(mtoon.outline_color),
        ),
        (
            "mtoon outline lighting mix",
            in_unit_interval(mtoon.outline_lighting_mix),
        ),
        (
            "mtoon uv animation scroll x speed",
            mtoon.uv_animation_scroll_x_speed.is_finite(),
        ),
        (
            "mtoon uv animation scroll y speed",
            mtoon.uv_animation_scroll_y_speed.is_finite(),
        ),
        (
            "mtoon uv animation rotation speed",
            mtoon.uv_animation_rotation_speed.is_finite(),
        ),
        (
            "mtoon render queue offset",
            (MTOON_RENDER_QUEUE_OFFSET_MIN..=MTOON_RENDER_QUEUE_OFFSET_MAX)
                .contains(&mtoon.render_queue_offset),
        ),
    ] {
        if !valid {
            return Err(Material3dAssetError::InvalidFactor(factor));
        }
    }
    for (slot, texture) in mtoon.texture_slots() {
        let Some(texture) = texture else { continue };
        if !texture.uv_transform.is_finite() {
            return Err(Material3dAssetError::InvalidUvTransform { slot });
        }
    }
    Ok(())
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
